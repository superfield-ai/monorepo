// agent/llm-cli.ts
// the GENERATOR's keyless local agent CLI (CONTRACTS §8, architecture §2/§5 Decision 7).
//
// This is the studio driver's model backend — it turns a prompt into assistant text
// by spawning a LOCAL agent CLI exactly the way eval/judge.js (and the superfield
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
//
// Unlike the judge (which DEGRADES to heuristic ranking when no backend is usable),
// GENERATION cannot degrade — without a model there is no spec. So if provider="off"
// or no backend produces text, runAgentCLI THROWS a clear, LOUD error (never silent).

import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const MODEL_ENV = process.env.SF_LLM_MODEL || '';
const DEFAULT_TIMEOUT_MS = Number(process.env.SF_LLM_TIMEOUT_MS || 150_000);

// Per-backend default model — the HIGH tier from the monorepo's MODEL_TIER_MAPPING.
// opencode/big-pickle is the keyless free model used in the monorepo's CI eval.
const DEFAULT_MODEL: Record<string, string> = { claude: 'opus', opencode: 'opencode/big-pickle' };

// Repo root: agent/ -> ../ is the framework root (the --dir opencode is given).
const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));

/** Fenced-or-braces JSON extraction (identical to eval/judge.js). */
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
function backendChain(provider: string): string[] {
  if (provider === 'off' || provider === 'none' || provider === 'disabled') return [];
  if (provider === 'claude') return ['claude'];
  if (provider === 'opencode') return ['opencode'];
  return ['claude', 'opencode']; // auto
}

function buildArgs(backend: string, model: string, prompt: string): string[] {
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

function runCli(
  backend: string,
  args: string[],
  timeoutMs: number,
): Promise<{ code: number | null; stdout: string; stderr: string }> {
  return new Promise((resolve, reject) => {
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
    const timer = setTimeout(() => {
      proc.kill('SIGKILL');
      reject(new Error(`${backend} timed out after ${timeoutMs}ms`));
    }, timeoutMs);
    proc.stdout.on('data', (c: Buffer) => out.push(c));
    proc.stderr.on('data', (c: Buffer) => err.push(c));
    proc.on('error', (e) => {
      clearTimeout(timer);
      reject(e); // e.g. ENOENT when the CLI is not installed
    });
    proc.on('close', (code) => {
      clearTimeout(timer);
      resolve({
        code,
        stdout: Buffer.concat(out).toString('utf8'),
        stderr: Buffer.concat(err).toString('utf8'),
      });
    });
  });
}

// Extract the final assistant text from each backend's structured output.
function parseClaude(run: { stdout: string }): string {
  const parsed = JSON.parse(run.stdout); // single JSON object
  if (parsed.is_error) throw new Error(`claude reported error: ${parsed.error ?? '(unknown)'}`);
  return String(parsed.result ?? '');
}

function parseOpencode(run: { stdout: string }): string {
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
      if (ev.type === 'error') throw new Error(`opencode reported error: ${ev.message ?? '(unknown)'}`);
    }
  }
  if (!sawSession && !text) throw new Error('opencode produced no session/text output');
  return text;
}

function modelFor(backend: string, override?: string): string {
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
 * @returns               { text, backend, model } from the first usable backend
 * @throws                a LOUD error if provider="off" or no backend is usable —
 *                        generation cannot silently degrade (CONTRACTS §8).
 */
export async function runAgentCLI(opts: {
  prompt: string;
  system?: string;
  provider?: string;
  model?: string;
  timeoutMs?: number;
}): Promise<{ text: string; backend: string; model: string }> {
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

  const failures: string[] = [];
  for (const backend of chain) {
    const model = modelFor(backend, opts.model);
    try {
      const run = await runCli(backend, buildArgs(backend, model, fullPrompt), timeoutMs);
      const text = backend === 'claude' ? parseClaude(run) : parseOpencode(run);
      if (!text || !text.trim()) throw new Error(`${backend} produced empty text`);
      return { text, backend, model };
    } catch (err: any) {
      const msg = err?.message ?? String(err);
      console.warn(`[agent/llm-cli] backend "${backend}" failed: ${msg} — trying next if any.`);
      failures.push(`${backend}: ${msg}`);
    }
  }

  // No backend produced text. LOUD failure — generation has nothing to fall back to.
  throw new Error(
    `[agent/llm-cli] no usable agent backend (tried: ${chain.join(', ')}). ` +
      `Failures — ${failures.join(' | ')}`,
  );
}

export default { runAgentCLI, extractJson };
