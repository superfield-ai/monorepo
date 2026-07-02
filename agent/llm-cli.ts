// agent/llm-cli.ts
// the GENERATOR's keyless local agent CLI (architecture §2/§5 Decision 7).
//
// This is the studio driver's model backend — it turns a prompt into assistant text
// by spawning a LOCAL agent CLI exactly the way testkit/judge.ts (and the superfield
// monorepo's `packages/core/agent.ts`) does. It mirrors judge.js's spawn pattern
// (backendChain / buildArgs / runCli / parseClaude / parseOpencode / modelFor) so the
// two share one keyless contract.
//
// KEYLESS BY DESIGN. No Anthropic SDK, no ANTHROPIC_API_KEY:
//   - provider "claude"   -> `claude --print --output-format json ...`  (local OAuth in
//                            CLAUDE_CONFIG_DIR / ~/.claude — no API key)
//   - provider "opencode" -> `opencode run --format json --model <free> ...` (a fresh
//                            opencode install reaches a free model with NO key/login —
//                            the keyless path used in CI)
//   - provider "auto"     -> try claude, fall back to opencode (mirrors agent.ts).
//   - provider "off"      -> generation is disabled.
// Knobs match the monorepo: SF_LLM_PROVIDER (claude|opencode|auto|off), SF_LLM_MODEL.
// SF_LLM_DEBUG=1 logs argv + raw output snippets; SF_LLM_TIMEOUT_MS overrides the timeout.
//
// Unlike the judge (which DEGRADES to heuristic ranking when no backend is usable),
// GENERATION cannot degrade — without a model there is no spec. So if provider="off"
// or no backend produces text, runAgentCLI THROWS a clear, LOUD error (never silent).
//
// OBSERVABILITY: every backend attempt logs a start / ✓ ok / ✗ fail line with timing and
// output sizes, and failures carry the subprocess's exit code, a stderr tail and a stdout
// head — never an opaque "(unknown)". The low-level runner is INJECTABLE (`deps.runCli`)
// and the parsers/arg-builders are exported, so the process interface is unit-testable
// WITHOUT spawning a real CLI (see test/agent-llm-cli.test.ts).

import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const MODEL_ENV = process.env.SF_LLM_MODEL || '';
const DEFAULT_TIMEOUT_MS = Number(process.env.SF_LLM_TIMEOUT_MS || 150_000);
const DEBUG = /^(1|true|yes|on)$/i.test(process.env.SF_LLM_DEBUG || '');

// Per-backend default model — the HIGH tier from the monorepo's MODEL_TIER_MAPPING.
// opencode/big-pickle is the keyless free model used in the monorepo's CI eval.
const DEFAULT_MODEL: Record<string, string> = { claude: 'opus', opencode: 'opencode/big-pickle' };

// Repo root: agent/ -> ../ is the framework root (the --dir opencode is given).
const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));

/** Structured result of running one backend subprocess (what the parsers consume). */
export interface RunResult {
  backend: string;
  code: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  stderr: string;
  durationMs: number;
}

/** One streamed agent event (Phase 4): a visible-output `token` delta or a `cot`
 * (chain-of-thought / thinking) delta. Relayed to watchers as agent-stream (§5/§8). */
export interface StreamEvent {
  kind: 'token' | 'cot';
  text: string;
}

/** The low-level runner seam — overridable in tests via runAgentCLI's `deps.runCli`.
 * `signal` (optional) aborts an in-flight subprocess (the studio steer loop, §10). */
export type RunCli = (
  backend: string,
  args: string[],
  timeoutMs: number,
  signal?: AbortSignal,
) => Promise<RunResult>;

// ---- logging ---------------------------------------------------------------
// Diagnostics go to STDERR so they never corrupt a stdout JSON consumer.
function log(line: string): void {
  console.error(`[agent/llm-cli] ${line}`);
}
function debug(line: string): void {
  if (DEBUG) console.error(`[agent/llm-cli:debug] ${line}`);
}

/** A compact, human-readable description of a subprocess result for error messages. */
export function describeRun(run: RunResult): string {
  const stderrTail = (run.stderr || '').trim().split(/\r?\n/).filter(Boolean).slice(-3).join(' ⏎ ').slice(0, 600);
  const stdoutHead = (run.stdout || '').trim().slice(0, 300).replace(/\s+/g, ' ');
  const exit = run.signal ? `signal=${run.signal}` : `exit=${run.code}`;
  return (
    `${exit} ${run.durationMs}ms` +
    (stdoutHead ? ` stdoutHead=${JSON.stringify(stdoutHead)}` : ' stdout=∅') +
    (stderrTail ? ` stderr=${JSON.stringify(stderrTail)}` : '')
  );
}

/** Fenced-or-braces JSON extraction (identical to testkit/judge.ts). */
export function extractJson(text: string): any | null {
  if (!text) return null;
  const fenced = text.match(/```(?:json)?\s*([\s\S]*?)```/i);
  const body = fenced ? fenced[1] : text;
  const start = body.indexOf('{');
  const end = body.lastIndexOf('}');
  if (start === -1 || end === -1 || end < start) return null;
  try {
    return JSON.parse(body.slice(start, end + 1));
  } catch (_) {
    return null;
  }
}

// Provider order to try, honoring the chosen provider (auto => claude then opencode).
export function backendChain(provider: string): string[] {
  if (provider === 'off' || provider === 'none' || provider === 'disabled') return [];
  if (provider === 'claude') return ['claude'];
  if (provider === 'opencode') return ['opencode'];
  return ['claude', 'opencode']; // auto
}

export function buildArgs(backend: string, model: string, prompt: string): string[] {
  if (backend === 'claude') {
    // local OAuth (CLAUDE_CONFIG_DIR / ~/.claude) — no API key.
    return [
      '--print',
      '--output-format',
      'json',
      '--dangerously-skip-permissions', // so file-read / tools run unattended
      '--max-turns',
      '6',
      '--model',
      model,
      prompt,
    ];
  }
  // opencode — keyless free model; JSONL events on stdout.
  return ['run', '--format', 'json', '--dir', REPO_ROOT, '--model', model, prompt];
}

/** Claude argv for the LINE-streaming path: `--output-format stream-json` (requires
 * `--verbose`) emits one JSON event per line as the turn progresses (Phase 4). */
export function buildStreamArgs(model: string, prompt: string): string[] {
  return [
    '--print',
    '--output-format',
    'stream-json',
    '--verbose', // stream-json requires --verbose
    '--dangerously-skip-permissions',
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

/** The streaming runner seam (Phase 4): like RunCli but also delivers each complete
 * stdout LINE to `onLine` as it arrives (for stream-json token relay, §5/§8). */
export type RunCliStream = (
  backend: string,
  args: string[],
  timeoutMs: number,
  onLine: (line: string) => void,
  signal?: AbortSignal,
) => Promise<RunResult>;

/**
 * Shared spawn + collect with timeout + abort. Returns the full buffered RunResult (so
 * error reporting / one-shot parsing is unchanged). If `onLine` is given, stdout is ALSO
 * split into lines and `onLine` is called per complete line as it arrives — the streaming
 * path (Phase 4). Both runCli (buffered) and runCliStream (line-emitting) delegate here,
 * so the timeout / abort / spawn behavior is identical.
 */
function spawnAndCollect(
  backend: string,
  args: string[],
  timeoutMs: number,
  signal?: AbortSignal,
  onLine?: (line: string) => void,
): Promise<RunResult> {
  return new Promise<RunResult>((resolve, reject) => {
    // Already aborted before we spawned anything — don't start the subprocess (§10).
    if (signal?.aborted) {
      const e = new Error(`${backend} aborted before start`);
      e.name = 'AbortError';
      reject(e);
      return;
    }
    const startedAt = Date.now();
    const proc = spawn(backend, args, {
      cwd: REPO_ROOT,
      stdio: ['ignore', 'pipe', 'pipe'],
      env: {
        ...process.env,
        // Claude Code authenticates via OAuth stored in CLAUDE_CONFIG_DIR; aliases
        // don't propagate to child processes, so set it explicitly (mirrors agent.ts).
        CLAUDE_CONFIG_DIR: process.env.CLAUDE_CONFIG_DIR ?? `${process.env.HOME}/.claude`,
      },
    });
    const out: Buffer[] = [];
    const err: Buffer[] = [];
    let timedOut = false;
    let aborted = false;
    let lineBuf = '';
    const timer = setTimeout(() => {
      timedOut = true;
      proc.kill('SIGKILL');
    }, timeoutMs);

    // Abort: kill the subprocess so a superseded steer generation stops promptly (§10).
    const onAbort = () => {
      aborted = true;
      proc.kill('SIGKILL');
    };
    if (signal) signal.addEventListener('abort', onAbort, { once: true });
    const cleanup = () => {
      clearTimeout(timer);
      if (signal) signal.removeEventListener('abort', onAbort);
    };

    proc.stdout.on('data', (c: Buffer) => {
      out.push(c);
      if (onLine) {
        lineBuf += c.toString('utf8');
        let nl: number;
        while ((nl = lineBuf.indexOf('\n')) >= 0) {
          const line = lineBuf.slice(0, nl);
          lineBuf = lineBuf.slice(nl + 1);
          try {
            onLine(line);
          } catch {
            /* a faulty line handler must never kill the run */
          }
        }
      }
    });
    proc.stderr.on('data', (c: Buffer) => err.push(c));
    proc.on('error', (e: any) => {
      cleanup();
      // e.g. ENOENT when the CLI is not installed — make it explicit.
      const why = e?.code === 'ENOENT' ? `command not found: ${backend}` : e?.message ?? String(e);
      reject(new Error(`${backend} could not be spawned (${why})`));
    });
    proc.on('close', (code, signal2) => {
      cleanup();
      const durationMs = Date.now() - startedAt;
      if (onLine && lineBuf.trim()) {
        try {
          onLine(lineBuf); // flush a trailing partial line (no terminating newline)
        } catch {
          /* ignore */
        }
      }
      if (aborted) {
        const e = new Error(`${backend} aborted after ${durationMs}ms (killed)`);
        e.name = 'AbortError';
        reject(e);
        return;
      }
      if (timedOut) {
        reject(new Error(`${backend} timed out after ${timeoutMs}ms (killed)`));
        return;
      }
      resolve({
        backend,
        code,
        signal: signal2,
        stdout: Buffer.concat(out).toString('utf8'),
        stderr: Buffer.concat(err).toString('utf8'),
        durationMs,
      });
    });
  });
}

/** Spawn one backend subprocess and collect its buffered result (the real `RunCli`). */
export const runCli: RunCli = (backend, args, timeoutMs, signal) =>
  spawnAndCollect(backend, args, timeoutMs, signal);

/** Spawn one backend subprocess, streaming each stdout line to `onLine` (the real
 * `RunCliStream`); still returns the full buffered RunResult for the final parse. */
export const runCliStream: RunCliStream = (backend, args, timeoutMs, onLine, signal) =>
  spawnAndCollect(backend, args, timeoutMs, signal, onLine);

// Extract the final assistant text from each backend's structured output. Both parsers
// receive the FULL RunResult so their errors can report exit code + stderr + a stdout head.

export function parseClaude(run: RunResult): string {
  let parsed: any;
  try {
    parsed = JSON.parse(run.stdout); // claude --output-format json => one JSON object
  } catch {
    throw new Error(`claude stdout was not JSON — ${describeRun(run)}`);
  }
  if (parsed.is_error) {
    // Surface whatever the CLI gave us instead of "(unknown)": error, subtype, or result.
    const why = parsed.error ?? parsed.subtype ?? parsed.result ?? '(no error/subtype field)';
    throw new Error(
      `claude reported error: ${why} [subtype=${parsed.subtype ?? '?'} num_turns=${parsed.num_turns ?? '?'} ${describeRun(run)}]`,
    );
  }
  const text = String(parsed.result ?? '');
  if (parsed.subtype && parsed.subtype !== 'success') {
    debug(`claude subtype=${parsed.subtype} num_turns=${parsed.num_turns ?? '?'}`);
  }
  return text;
}

export function parseOpencode(run: RunResult): string {
  // JSONL events; the assistant text lives in `{type:"text", part:{text}}` events.
  let text = '';
  let sawSession = false;
  for (const line of run.stdout.split(/\r?\n/)) {
    const t = line.trim();
    if (!t.startsWith('{')) continue;
    let ev: any;
    try {
      ev = JSON.parse(t);
    } catch {
      continue;
    }
    if (ev && typeof ev === 'object') {
      if (ev.sessionID) sawSession = true;
      if (ev.type === 'text' && ev.part && typeof ev.part.text === 'string') text = ev.part.text;
      if (ev.type === 'error') {
        throw new Error(`opencode reported error: ${ev.message ?? '(no message)'} — ${describeRun(run)}`);
      }
    }
  }
  if (!sawSession && !text) {
    throw new Error(`opencode produced no session/text output — ${describeRun(run)}`);
  }
  return text;
}

function parseFor(backend: string, run: RunResult): string {
  return backend === 'claude' ? parseClaude(run) : parseOpencode(run);
}

export function modelFor(backend: string, override?: string): string {
  return override || MODEL_ENV || DEFAULT_MODEL[backend];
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
      const run = await exec(backend, args, timeoutMs, opts.signal);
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
