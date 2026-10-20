// agent/keyless-cli.ts
// The ONE keyless local-agent-CLI contract shared by the GENERATOR (agent/llm-cli.ts)
// and the adversarial model-JUDGE (vamp/judge.ts) — architecture §2/§5 Decision 7.
//
// Both consumers turn a prompt into assistant text by spawning a LOCAL agent CLI exactly
// the way the superfield monorepo's `packages/core/agent.ts` does. This module is the
// single source of that contract: the provider chain, per-backend argv, model tiers,
// OAuth env, spawn/timeout/abort engine, and structured-output parsing. A change to any
// of those (argv, provider chain, model tiers, OAuth env, parsing) is made HERE ONCE and
// both consumers pick it up — previously each maintained a private copy that had already
// diverged (the judge shipped weaker "(unknown)" error strings and no abort support).
//
// KEYLESS BY DESIGN. No Anthropic SDK, no ANTHROPIC_API_KEY:
//   - provider "claude"   -> `claude --print --output-format json ...`  (local OAuth in
//                            CLAUDE_CONFIG_DIR / ~/.claude — no API key). It runs with an
//                            explicit allow list (claudePermissionArgs), never a bypass.
//   - provider "opencode" -> `opencode run --format json --model <free> ...` (a fresh
//                            opencode install reaches a free model with NO key/login —
//                            the keyless path used in CI). Its allow list travels in
//                            OPENCODE_PERMISSION (buildEnv).
//   - provider "auto"     -> try claude, fall back to opencode (mirrors agent.ts).
//   - provider "off"      -> no backend (the caller decides whether that is fatal:
//                            generation THROWS, the judge DEGRADES to heuristic ranking).
// Knobs match the monorepo: SF_LLM_PROVIDER (claude|opencode|auto|off), SF_LLM_MODEL.
// SF_LLM_DEBUG=1 logs raw output snippets.
//
// LAYERING: this module imports only node builtins — never fabric/ or server/ — so a
// tooling consumer (vamp/judge.ts) that routes through it gains no framework-core
// dependency (architecture C17; issue #60 AC).
//
// OBSERVABILITY: failures carry the subprocess's exit code, a stderr tail and a stdout
// head via describeRun — never an opaque "(unknown)". The low-level runner is INJECTABLE
// (`RunCli` / `RunCliStream` seams) and the parsers/arg-builders are exported, so the
// process interface is unit-testable WITHOUT spawning a real CLI (see
// test/agent-llm-cli.test.ts).

import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { dirname, isAbsolute } from 'node:path';

const MODEL_ENV = process.env.SF_LLM_MODEL || '';
const DEBUG = /^(1|true|yes|on)$/i.test(process.env.SF_LLM_DEBUG || '');

// Per-backend default model — the HIGH tier from the monorepo's MODEL_TIER_MAPPING.
// opencode/big-pickle is the keyless free model used in the monorepo's CI eval.
export const DEFAULT_MODEL: Record<string, string> = { claude: 'opus', opencode: 'opencode/big-pickle' };

// Repo root: this module lives in agent/ (one level below the framework root), so `../`
// is that root — the same value both consumers computed from their own agent/ + vamp/
// locations. It is the cwd for spawn and the `--dir` opencode is given.
export const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));

/** Structured result of running one backend subprocess (what the parsers consume). */
export interface RunResult {
  backend: string;
  code: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  stderr: string;
  durationMs: number;
}

/** The low-level runner seam — overridable in tests via runAgentCLI's `deps.runCli`.
 * `signal` (optional) aborts an in-flight subprocess (the studio steer loop, §10). */
export type RunCli = (
  backend: string,
  args: string[],
  timeoutMs: number,
  signal?: AbortSignal,
  env?: Record<string, string>,
) => Promise<RunResult>;

/** The streaming runner seam (Phase 4): like RunCli but also delivers each complete
 * stdout LINE to `onLine` as it arrives (for stream-json token relay, §5/§8). */
export type RunCliStream = (
  backend: string,
  args: string[],
  timeoutMs: number,
  onLine: (line: string) => void,
  signal?: AbortSignal,
  env?: Record<string, string>,
) => Promise<RunResult>;

// ---- logging ---------------------------------------------------------------
// Diagnostics go to STDERR so they never corrupt a stdout JSON consumer.
function debug(line: string): void {
  if (DEBUG) console.error(`[agent/keyless-cli:debug] ${line}`);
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

/** Fenced-or-braces JSON extraction from an assistant reply (both consumers use this). */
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

/**
 * What one task may touch. The default (no fields) grants NO tools at all.
 * `readPaths` lists absolute file paths the agent may read, and nothing else.
 * The judge passes the screenshot path. The generator passes nothing.
 */
export interface CliAccess {
  readPaths?: string[];
}

// The claude flag that turns every permission check off. Studio must never pass it.
// The test suite asserts it is absent from every argv this module builds.
export const CLAUDE_BYPASS_FLAG = '--dangerously-skip-permissions';

function readTargets(access: CliAccess): { files: string[]; dirs: string[] } {
  const files = [...new Set(access.readPaths ?? [])];
  for (const f of files) {
    // The claude allow list is comma or space separated. A path with either would split.
    if (!isAbsolute(f) || /[\s,()]/.test(f)) {
      throw new Error(`[agent/keyless-cli] read path must be absolute with no spaces, commas or parens: ${f}`);
    }
  }
  return { files, dirs: [...new Set(files.map((f) => dirname(f)))] };
}

/**
 * The claude permission flags for one task (see docs/architecture.md "Agent CLI allow list").
 * - `--permission-mode dontAsk`: any tool call not on the allow list is denied.
 *   No prompt appears, and nothing is bypassed.
 * - `--strict-mcp-config`: no MCP servers load from the user's config.
 * - `--tools`: the only built-in tools that exist this run. Empty means none.
 * - `--allowedTools Read(//<file>)`: the one file each read may target.
 * - `--add-dir <dir>`: the folder that holds that file, so Read can reach it.
 */
export function claudePermissionArgs(access: CliAccess = {}): string[] {
  const { files, dirs } = readTargets(access);
  const args = ['--permission-mode', 'dontAsk', '--strict-mcp-config', '--tools', files.length ? 'Read' : ''];
  if (files.length) {
    // `//` marks an absolute path in a claude permission rule.
    args.push('--allowedTools', files.map((f) => `Read(/${f})`).join(','));
    for (const d of dirs) args.push('--add-dir', d);
  }
  return args;
}

/**
 * The opencode permission config for one task, passed as OPENCODE_PERMISSION.
 * opencode allows every tool by default, so Studio denies all of them first.
 * Then it allows a read of each listed file, and nothing else.
 */
export function opencodePermission(access: CliAccess = {}): Record<string, unknown> {
  const { files, dirs } = readTargets(access);
  const perm: Record<string, unknown> = { '*': 'deny' };
  if (files.length) {
    perm.read = { '*': 'deny', ...Object.fromEntries(files.map((f) => [f, 'allow'])) };
    perm.external_directory = { '*': 'deny', ...Object.fromEntries(dirs.map((d) => [`${d}/*`, 'allow'])) };
  }
  return perm;
}

export function buildArgs(backend: string, model: string, prompt: string, access: CliAccess = {}): string[] {
  if (backend === 'claude') {
    // local OAuth (CLAUDE_CONFIG_DIR / ~/.claude) — no API key.
    return [
      '--print',
      '--output-format',
      'json',
      ...claudePermissionArgs(access),
      '--max-turns',
      '6',
      '--model',
      model,
      prompt,
    ];
  }
  // opencode — keyless free model; JSONL events on stdout. Never pass `--auto`.
  // Its permissions travel in the env instead (buildEnv).
  return ['run', '--format', 'json', '--dir', REPO_ROOT, '--model', model, prompt];
}

/** Extra env for one task. opencode reads its permission config from OPENCODE_PERMISSION. */
export function buildEnv(backend: string, access: CliAccess = {}): Record<string, string> {
  if (backend === 'opencode') return { OPENCODE_PERMISSION: JSON.stringify(opencodePermission(access)) };
  return {};
}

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
  extraEnv: Record<string, string> = {},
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
        // Per-task permission config (buildEnv), e.g. OPENCODE_PERMISSION.
        ...extraEnv,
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
export const runCli: RunCli = (backend, args, timeoutMs, signal, env) =>
  spawnAndCollect(backend, args, timeoutMs, signal, undefined, env);

/** Spawn one backend subprocess, streaming each stdout line to `onLine` (the real
 * `RunCliStream`); still returns the full buffered RunResult for the final parse. */
export const runCliStream: RunCliStream = (backend, args, timeoutMs, onLine, signal, env) =>
  spawnAndCollect(backend, args, timeoutMs, signal, onLine, env);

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

/** Parse the final assistant text for whichever backend produced `run`. */
export function parseFor(backend: string, run: RunResult): string {
  return backend === 'claude' ? parseClaude(run) : parseOpencode(run);
}

export function modelFor(backend: string, override?: string): string {
  return override || MODEL_ENV || DEFAULT_MODEL[backend];
}
