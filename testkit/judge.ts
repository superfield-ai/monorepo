// eval/judge.ts
// PART B — adversarial model-judge panel (protocol §11; WP §7.2 step 4).
//
// RANKING ONLY — never a gate (C8: completeness gates, quality only ranks). A panel
// of N independent judges each scores the rendered screenshot with a deliberate bias
// to REFUTE quality claims; a "pass" survives only on MAJORITY agreement.
//
// KEYLESS BY DESIGN. The judge does NOT use the Anthropic SDK or ANTHROPIC_API_KEY.
// It spawns a LOCAL agent CLI the same way the superfield monorepo's `agent.ts` does:
//   - provider "claude"   -> `claude --print --output-format json ...`  (local OAuth in
//                            CLAUDE_CONFIG_DIR / ~/.claude — no API key)
//   - provider "opencode" -> `opencode run --format json --model <free> ...` (a fresh
//                            opencode install reaches a free model with NO key/login —
//                            this is the keyless path used in CI)
//   - provider "auto"     -> try claude, fall back to opencode (mirrors agent.ts).
// Knobs match the monorepo: SF_LLM_PROVIDER (claude|opencode|auto|off), SF_LLM_MODEL.
//
// Graceful degradation (architecture §5 Decision 7 / C9 spirit): if no backend is usable (CLI absent,
// not authenticated, errors, or provider="off"), the judge DEGRADES to heuristic-only
// ranking and that degradation is LOGGED (console.warn), never silent. A single failed
// panelist degrades that one vote (logged) rather than crashing the run.

import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const PROVIDER = (process.env.SF_LLM_PROVIDER || 'auto').toLowerCase();
const MODEL_ENV = process.env.SF_LLM_MODEL || '';
const DEFAULT_PANEL = Number(process.env.SF_JUDGE_PANEL || 3);
const CALL_TIMEOUT_MS = Number(process.env.SF_JUDGE_TIMEOUT_MS || 150_000);

// Per-backend default model — the HIGH tier from the monorepo's MODEL_TIER_MAPPING.
// opencode/big-pickle is the keyless free model used in the monorepo's CI eval.
const DEFAULT_MODEL: Record<string, string> = { claude: 'opus', opencode: 'opencode/big-pickle' };

const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));

const SYSTEM_PROMPT = [
  'You are an ADVERSARIAL UI quality judge on a panel. Your job is to REFUTE the claim',
  'that the rendered interface is high quality. Assume it is flawed until the pixels',
  'prove otherwise. Judge ONLY visual/design quality — visual hierarchy, spacing,',
  'density, alignment, legibility, on-design consistency, and obvious accessibility',
  'affordances visible in the screenshot. Do NOT judge feature completeness (a separate',
  'axis grades that). Be harsh and specific. `pass` is true ONLY if quality is clearly',
  'good despite your adversarial bias.',
].join('\n');

function buildPrompt(task: string, screenshotPath: string): string {
  return [
    SYSTEM_PROMPT,
    '',
    `View the screenshot PNG at this absolute path using your file-read tool: ${screenshotPath}`,
    '',
    `TASK the interface was generated for:\n${task}`,
    '',
    'Adversarially judge the VISUAL QUALITY of that screenshot. Respond with ONLY a',
    'single JSON object, no prose and no code fences:',
    '{ "pass": boolean, "score": number (0..1), "critique": string }',
  ].join('\n');
}

function extractJson(text: string): any {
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

function buildArgs(backend: string, model: string, prompt: string): string[] {
  if (backend === 'claude') {
    // local OAuth (CLAUDE_CONFIG_DIR / ~/.claude) — no API key.
    return [
      '--print',
      '--output-format',
      'json',
      '--dangerously-skip-permissions', // so the Read(image) tool runs unattended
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

function runCli(backend: string, args: string[]): Promise<{ code: number | null; stdout: string; stderr: string }> {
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
      reject(new Error(`${backend} timed out after ${CALL_TIMEOUT_MS}ms`));
    }, CALL_TIMEOUT_MS);
    proc.stdout.on('data', (c) => out.push(c));
    proc.stderr.on('data', (c) => err.push(c));
    proc.on('error', (e) => {
      clearTimeout(timer);
      reject(e); // e.g. ENOENT when the CLI is not installed
    });
    proc.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, stdout: Buffer.concat(out).toString('utf8'), stderr: Buffer.concat(err).toString('utf8') });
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
    let ev;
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

async function oneVote(backend: string, model: string, prompt: string) {
  const run = await runCli(backend, buildArgs(backend, model, prompt));
  const text = backend === 'claude' ? parseClaude(run) : parseOpencode(run);
  const parsed = extractJson(text);
  if (!parsed || typeof parsed.pass !== 'boolean') {
    throw new Error(`${backend} returned no parseable verdict`);
  }
  return {
    backend,
    pass: !!parsed.pass,
    score:
      typeof parsed.score === 'number' ? Math.max(0, Math.min(1, parsed.score)) : parsed.pass ? 1 : 0,
    critique: String(parsed.critique ?? ''),
  };
}

// Provider order to try, honoring SF_LLM_PROVIDER (auto => claude then opencode).
function backendChain(): string[] {
  if (PROVIDER === 'off' || PROVIDER === 'none' || PROVIDER === 'disabled') return [];
  if (PROVIDER === 'claude') return ['claude'];
  if (PROVIDER === 'opencode') return ['opencode'];
  return ['claude', 'opencode']; // auto
}

function modelFor(backend: string): string {
  return MODEL_ENV || DEFAULT_MODEL[backend];
}

/**
 * runJudge(variant, { task, panel, screenshotPath }) -> verdict
 *   degraded: true  => no usable backend / no screenshot / all votes failed; RANK ON HEURISTICS.
 *   degraded: false => { backend, model, panel, majorityPass, passVotes, total, score, votes }
 */
export async function runJudge(
  variant: any,
  { task, panel = DEFAULT_PANEL, screenshotPath }: { task?: string; panel?: number; screenshotPath?: string } = {},
): Promise<any> {
  const chain = backendChain();
  if (chain.length === 0) {
    const msg =
      '[eval/judge] SF_LLM_PROVIDER=off — SKIPPING adversarial judge; ranking on heuristics only (degraded, not silent).';
    console.warn(msg);
    return { skipped: true, degraded: true, reason: 'provider off', votes: [] };
  }

  // Resolve the screenshot file path the CLI agent will read.
  let shotPath = screenshotPath;
  if (!shotPath && typeof variant?.screenshotPath === 'string') shotPath = variant.screenshotPath;
  if (!shotPath) {
    console.warn(
      '[eval/judge] no screenshot path provided — SKIPPING judge; ranking on heuristics (degraded, not silent).',
    );
    return { skipped: true, degraded: true, reason: 'no screenshot', votes: [] };
  }

  // Pick the first backend in the chain that produces at least one parseable vote.
  for (const backend of chain) {
    const model = modelFor(backend);
    const prompt = buildPrompt(task ?? '', shotPath);
    const votes: any[] = [];
    let backendUsable = false;
    for (let i = 0; i < panel; i++) {
      try {
        const v = await oneVote(backend, model, prompt);
        votes.push(v);
        backendUsable = true;
      } catch (err: any) {
        console.warn(
          `[eval/judge] ${backend} panelist ${i + 1}/${panel} failed: ${err?.message ?? err}`,
        );
        votes.push(null);
        // If the very first vote failed because the backend is unavailable
        // (ENOENT / auth / non-JSON), don't waste the rest of the panel — move on.
        if (!backendUsable && i === 0) break;
      }
    }

    const valid = votes.filter((v) => v && typeof v.pass === 'boolean');
    if (valid.length === 0) {
      console.warn(`[eval/judge] backend "${backend}" produced no usable votes — trying next backend if any.`);
      continue;
    }

    const passVotes = valid.filter((v) => v.pass).length;
    const majorityPass = passVotes > valid.length / 2;
    const score = valid.reduce((a, v) => a + (v.score ?? 0), 0) / valid.length;
    return {
      skipped: false,
      degraded: false,
      backend,
      model,
      panel,
      majorityPass,
      passVotes,
      total: valid.length,
      score: Math.round(score * 1000) / 1000,
      votes,
    };
  }

  console.warn(
    '[eval/judge] no usable judge backend (tried: ' +
      chain.join(', ') +
      ') — ranking on heuristics only (degraded, not silent).',
  );
  return { skipped: true, degraded: true, reason: 'no usable backend', votes: [] };
}

export default { runJudge };
