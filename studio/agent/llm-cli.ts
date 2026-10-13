// agent/llm-cli.ts
// the GENERATOR's keyless local agent CLI (architecture §2/§5 Decision 7).
//
// This is the studio driver's model backend — it turns a prompt into assistant text by
// spawning a LOCAL agent CLI. The keyless CONTRACT it shares with vamp/judge.ts (the
// provider chain, per-backend argv, model tiers, OAuth env, spawn/timeout/abort engine,
// and structured-output parsing) lives in ONE place — ./keyless-cli — so a change to
// argv/provider-chain/model-tier/parsing is made once and both consumers pick it up
// (issue #60). This file keeps only the GENERATOR-specific concerns on top of that
// contract: the fallback ORCHESTRATION (runAgentCLI) and the claude stream-json path
// (runAgentStream / buildStreamArgs / parseClaudeStreamLine, Phase 4).
//
// KEYLESS BY DESIGN — see ./keyless-cli for the provider/model/argv/env details.
// Knobs match the monorepo: SF_LLM_PROVIDER (claude|opencode|auto|off), SF_LLM_MODEL.
// SF_LLM_DEBUG=1 logs argv + raw output snippets; SF_LLM_TIMEOUT_MS overrides the timeout.
//
// Unlike the judge (which DEGRADES to heuristic ranking when no backend is usable),
// GENERATION cannot degrade — without a model there is no spec. So if provider="off"
// or no backend produces text, runAgentCLI THROWS a clear, LOUD error (never silent).

import {
  DEFAULT_MODEL,
  REPO_ROOT,
  describeRun,
  extractJson,
  backendChain,
  buildArgs,
  buildEnv,
  claudePermissionArgs,
  opencodePermission,
  CLAUDE_BYPASS_FLAG,
  runCli,
  runCliStream,
  parseClaude,
  parseOpencode,
  parseFor,
  modelFor,
  type RunResult,
  type RunCli,
  type RunCliStream,
  type CliAccess,
} from './keyless-cli';

// Re-export the shared keyless-CLI contract so this module's long-standing public surface
// (imported by test/agent-llm-cli.test.ts, agent/driver.ts, studio/bin/studio.ts) is
// unchanged even though the primitives now live in ./keyless-cli.
export {
  DEFAULT_MODEL,
  REPO_ROOT,
  describeRun,
  extractJson,
  backendChain,
  buildArgs,
  buildEnv,
  claudePermissionArgs,
  opencodePermission,
  CLAUDE_BYPASS_FLAG,
  runCli,
  runCliStream,
  parseClaude,
  parseOpencode,
  parseFor,
  modelFor,
};
export type { RunResult, RunCli, RunCliStream, CliAccess };

const DEFAULT_TIMEOUT_MS = Number(process.env.SF_LLM_TIMEOUT_MS || 150_000);
const DEBUG = /^(1|true|yes|on)$/i.test(process.env.SF_LLM_DEBUG || '');

// ---- logging ---------------------------------------------------------------
// Diagnostics go to STDERR so they never corrupt a stdout JSON consumer.
function log(line: string): void {
  console.error(`[agent/llm-cli] ${line}`);
}
function debug(line: string): void {
  if (DEBUG) console.error(`[agent/llm-cli:debug] ${line}`);
}

/** One streamed agent event (Phase 4): a visible-output `token` delta or a `cot`
 * (chain-of-thought / thinking) delta. Relayed to watchers as agent-stream (§5/§8). */
export interface StreamEvent {
  kind: 'token' | 'cot';
  text: string;
}

/** Claude argv for the LINE-streaming path: `--output-format stream-json` (requires
 * `--verbose`) emits one JSON event per line as the turn progresses (Phase 4).
 * Generation needs no tools: the spec, seed and task are all inline in the prompt.
 * So the stream runs with the empty allow list (claudePermissionArgs with no access). */
export function buildStreamArgs(model: string, prompt: string): string[] {
  return [
    '--print',
    '--output-format',
    'stream-json',
    '--verbose', // stream-json requires --verbose
    ...claudePermissionArgs(),
    '--max-turns',
    '6',
    '--model',
    model,
    prompt,
  ];
}

/**
 * Parse ONE claude `stream-json` line into { events, result?, error? } (pure, Phase 4).
 * Assistant `text` blocks become `token` events; `thinking` blocks become `cot` events;
 * the terminal `{type:'result'}` carries the authoritative final text (or an error).
 * Non-JSON / unrecognized lines yield no events (forward-compatible).
 */
export function parseClaudeStreamLine(line: string): {
  events: StreamEvent[];
  result?: string;
  error?: string;
} {
  const t = (line || '').trim();
  if (!t.startsWith('{')) return { events: [] };
  let ev: any;
  try {
    ev = JSON.parse(t);
  } catch {
    return { events: [] };
  }
  const events: StreamEvent[] = [];
  if (ev && ev.type === 'assistant' && ev.message && Array.isArray(ev.message.content)) {
    for (const b of ev.message.content) {
      if (b && b.type === 'text' && typeof b.text === 'string') events.push({ kind: 'token', text: b.text });
      else if (b && b.type === 'thinking' && typeof b.thinking === 'string') events.push({ kind: 'cot', text: b.thinking });
    }
  }
  if (ev && ev.type === 'result') {
    if (ev.is_error) {
      return { events, error: String(ev.error ?? ev.subtype ?? ev.result ?? 'claude stream error') };
    }
    if (typeof ev.result === 'string') return { events, result: ev.result };
  }
  return { events };
}

/**
 * Run the keyless local agent CLI for ONE prompt and return its assistant text.
 *
 * @param opts.prompt     the user prompt (required)
 * @param opts.system     optional system framing, prepended to the prompt (the CLIs
 *                        take a single prompt arg, so we fold system in like judge.js)
 * @param opts.provider   claude | opencode | auto | off (default: SF_LLM_PROVIDER || auto)
 * @param opts.model      model override (default: SF_LLM_MODEL || per-backend default)
 * @param opts.timeoutMs  per-call timeout (default: SF_LLM_TIMEOUT_MS || 150000)
 * @param deps.runCli     INJECTABLE low-level runner (default: the real spawn). Tests pass
 *                        a fake so the orchestration is exercised without a real subprocess.
 * @returns               { text, backend, model, durationMs } from the first usable backend
 * @throws                a LOUD, DETAILED error if provider="off" or no backend is usable —
 *                        generation cannot silently degrade (architecture §5 Decision 7). The message
 *                        aggregates every backend's failure reason (exit code + stderr).
 */
export async function runAgentCLI(
  opts: {
    prompt: string;
    system?: string;
    provider?: string;
    model?: string;
    timeoutMs?: number;
    // Abort an in-flight generation (the studio steer loop, §10). When aborted, the
    // chain stops immediately (no fallback to the next backend) and an AbortError throws.
    signal?: AbortSignal;
  },
  deps: { runCli?: RunCli } = {},
): Promise<{ text: string; backend: string; model: string; durationMs: number }> {
  const exec = deps.runCli ?? runCli;
  const provider = (opts.provider || process.env.SF_LLM_PROVIDER || 'auto').toLowerCase();
  const timeoutMs = opts.timeoutMs ?? DEFAULT_TIMEOUT_MS;
  const fullPrompt = opts.system ? `${opts.system}\n\n${opts.prompt}` : opts.prompt;

  const chain = backendChain(provider);
  if (chain.length === 0) {
    throw new Error(
      `[agent/llm-cli] generation needs a model backend but provider="${provider}" disables it ` +
        `(set SF_LLM_PROVIDER=claude|opencode|auto). Generation cannot degrade.`,
    );
  }

  debug(`provider=${provider} chain=[${chain.join(', ')}] prompt=${fullPrompt.length}c timeout=${timeoutMs}ms`);

  const failures: string[] = [];
  for (const backend of chain) {
    if (opts.signal?.aborted) {
      const e = new Error('[agent/llm-cli] generation aborted');
      e.name = 'AbortError';
      throw e;
    }
    const model = modelFor(backend, opts.model);
    const args = buildArgs(backend, model, fullPrompt);
    log(`→ generating via ${backend} (model=${model}, prompt=${fullPrompt.length} chars)…`);
    debug(`${backend} argv: ${[backend, ...args.slice(0, -1)].join(' ')} <prompt:${fullPrompt.length}c>`);
    try {
      // Generation reads nothing from disk, so it gets the empty allow list.
      const run = await exec(backend, args, timeoutMs, opts.signal, buildEnv(backend));
      const text = parseFor(backend, run);
      if (!text || !text.trim()) {
        throw new Error(`${backend} produced empty text — ${describeRun(run)}`);
      }
      log(`✓ ${backend} ok in ${run.durationMs}ms (text=${text.length} chars)`);
      if (DEBUG) debug(`${backend} text head: ${JSON.stringify(text.slice(0, 200))}`);
      return { text, backend, model, durationMs: run.durationMs };
    } catch (err: any) {
      // An abort is intentional cancellation (a newer steer superseded this run) —
      // stop immediately, never fall through to another backend (§10).
      if (err?.name === 'AbortError' || opts.signal?.aborted) throw err;
      const msg = err?.message ?? String(err);
      log(`✗ ${backend} failed: ${msg}${chain.length > 1 ? ' — trying next backend if any.' : ''}`);
      failures.push(`${backend}: ${msg}`);
    }
  }

  // No backend produced text. LOUD failure — generation has nothing to fall back to.
  throw new Error(
    `[agent/llm-cli] no usable agent backend (tried: ${chain.join(', ')}).\n  ` + failures.join('\n  '),
  );
}

/**
 * Stream a claude `stream-json` turn, emitting token / cot deltas to `onEvent` as they
 * arrive and returning the final assistant text (Phase 4). Same return shape as
 * runAgentCLI so it is a drop-in for generateSpec's injectable `runAgent`. The studio
 * relays each event to watchers as agent-stream (§5/§8).
 *
 * DEGRADES to a one-shot when streaming is not applicable or fails: when claude is not
 * the leading backend (e.g. provider=opencode), or the stream errors for a non-abort
 * reason, it falls back to runAgentCLI (the full one-shot chain) and emits the whole
 * text as a single `token` event — so the caller always gets a result + at least one
 * event (architecture §5 Decision 7: degrade gracefully, logged not silent). Aborts are NOT degraded.
 */
export async function runAgentStream(
  opts: {
    prompt: string;
    system?: string;
    provider?: string;
    model?: string;
    timeoutMs?: number;
    signal?: AbortSignal;
  },
  onEvent: (ev: StreamEvent) => void,
  deps: { runCli?: RunCli; runCliStream?: RunCliStream } = {},
): Promise<{ text: string; backend: string; model: string; durationMs: number }> {
  const provider = (opts.provider || process.env.SF_LLM_PROVIDER || 'auto').toLowerCase();
  const timeoutMs = opts.timeoutMs ?? DEFAULT_TIMEOUT_MS;
  const fullPrompt = opts.system ? `${opts.system}\n\n${opts.prompt}` : opts.prompt;
  const chain = backendChain(provider);

  // Stream only when claude leads the chain (claude/auto). Otherwise degrade below.
  if (chain[0] === 'claude') {
    if (opts.signal?.aborted) {
      const e = new Error('[agent/llm-cli] generation aborted');
      e.name = 'AbortError';
      throw e;
    }
    const exec = deps.runCliStream ?? runCliStream;
    const model = modelFor('claude', opts.model);
    const args = buildStreamArgs(model, fullPrompt);
    log(`→ streaming via claude (model=${model}, prompt=${fullPrompt.length} chars)…`);
    try {
      let finalText = '';
      let accum = '';
      let streamError: string | undefined;
      const run = await exec(
        'claude',
        args,
        timeoutMs,
        (line) => {
          const { events, result, error } = parseClaudeStreamLine(line);
          for (const e of events) {
            if (e.kind === 'token') accum += e.text;
            onEvent(e);
          }
          if (typeof result === 'string') finalText = result;
          if (error) streamError = error;
        },
        opts.signal,
      );
      if (streamError) throw new Error(`claude stream reported error: ${streamError} — ${describeRun(run)}`);
      const text = finalText || accum;
      if (!text || !text.trim()) throw new Error(`claude stream produced no text — ${describeRun(run)}`);
      log(`✓ claude stream ok in ${run.durationMs}ms (text=${text.length} chars)`);
      return { text, backend: 'claude', model, durationMs: run.durationMs };
    } catch (err: any) {
      // Aborts are intentional — never degrade them to a one-shot retry (§10).
      if (err?.name === 'AbortError' || opts.signal?.aborted) throw err;
      log(`✗ claude stream failed: ${err?.message ?? err} — degrading to one-shot.`);
    }
  }

  // Degrade: one-shot via the full chain; emit the whole text as a single token event.
  const r = await runAgentCLI(opts, { runCli: deps.runCli });
  onEvent({ kind: 'token', text: r.text });
  return r;
}

export default {
  runAgentCLI,
  runAgentStream,
  extractJson,
  backendChain,
  buildArgs,
  buildStreamArgs,
  parseClaude,
  parseOpencode,
  parseClaudeStreamLine,
  runCli,
  runCliStream,
};
