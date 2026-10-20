// vamp/judge.ts
// PART B — adversarial model-judge panel (protocol §11; WP §7.2 step 4).
//
// RANKING ONLY — never a gate (C8: completeness gates, quality only ranks). A panel
// of N independent judges each scores the rendered screenshot with a deliberate bias
// to REFUTE quality claims; a "pass" survives only on MAJORITY agreement.
//
// KEYLESS BY DESIGN. The judge does NOT use the Anthropic SDK or ANTHROPIC_API_KEY.
// It spawns a LOCAL agent CLI through the ONE shared keyless contract in
// ../agent/keyless-cli — the SAME primitives the generator (agent/llm-cli.ts) uses, so a
// change to argv/provider-chain/model-tier/parsing is made once for both (issue #60).
// The judge previously kept private copies of these that had DIVERGED (weaker
// "(unknown)" error strings, no abort support); it now inherits the stronger contract:
// exit-code + stderr + stdout-head error reporting via describeRun, and abort support.
//   - provider "claude"   -> `claude --print --output-format json ...`  (local OAuth in
//                            CLAUDE_CONFIG_DIR / ~/.claude — no API key)
//   - provider "opencode" -> `opencode run --format json --model <free> ...` (keyless CI path)
//   - provider "auto"     -> try claude, fall back to opencode.
// Knobs match the monorepo: SF_LLM_PROVIDER (claude|opencode|auto|off), SF_LLM_MODEL.
//
// LAYERING: ../agent/keyless-cli imports only node builtins, so routing the judge through
// it drags NO fabric/ or server/ dependency into vamp/ (architecture C17; issue #60 AC).
//
// Graceful degradation (architecture §5 Decision 7 / C9 spirit): if no backend is usable (CLI absent,
// not authenticated, errors, or provider="off"), the judge DEGRADES to heuristic-only
// ranking and that degradation is LOGGED (console.warn), never silent. A single failed
// panelist degrades that one vote (logged) rather than crashing the run.

import {
  backendChain,
  buildArgs,
  buildEnv,
  extractJson,
  modelFor,
  parseFor,
  runCli,
  type RunCli,
} from '../agent/keyless-cli';

const PROVIDER = (process.env.SF_LLM_PROVIDER || 'auto').toLowerCase();
const DEFAULT_PANEL = Number(process.env.SF_JUDGE_PANEL || 3);
const CALL_TIMEOUT_MS = Number(process.env.SF_JUDGE_TIMEOUT_MS || 150_000);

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

async function oneVote(backend: string, model: string, prompt: string, shotPath: string, exec: RunCli) {
  // The judge's only tool is a read of this one screenshot (docs/architecture.md "Agent CLI allow list").
  const access = { readPaths: [shotPath] };
  const run = await exec(backend, buildArgs(backend, model, prompt, access), CALL_TIMEOUT_MS, undefined, buildEnv(backend, access));
  const text = parseFor(backend, run);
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

/**
 * runJudge(variant, { task, panel, screenshotPath }) -> verdict
 *   degraded: true  => no usable backend / no screenshot / all votes failed; RANK ON HEURISTICS.
 *   degraded: false => { backend, model, panel, majorityPass, passVotes, total, score, votes }
 *
 * `deps.runCli` is the INJECTABLE shared keyless runner (default: the real spawn), so the
 * offline test can drive the judge through fixture stdout without spawning a real CLI.
 */
export async function runJudge(
  variant: any,
  {
    task,
    panel = DEFAULT_PANEL,
    screenshotPath,
    provider,
  }: { task?: string; panel?: number; screenshotPath?: string; provider?: string } = {},
  deps: { runCli?: RunCli } = {},
): Promise<any> {
  const exec = deps.runCli ?? runCli;
  const chain = backendChain((provider ?? PROVIDER).toLowerCase());
  if (chain.length === 0) {
    const msg =
      '[vamp/judge] SF_LLM_PROVIDER=off — SKIPPING adversarial judge; ranking on heuristics only (degraded, not silent).';
    console.warn(msg);
    return { skipped: true, degraded: true, reason: 'provider off', votes: [] };
  }

  // Resolve the screenshot file path the CLI agent will read.
  let shotPath = screenshotPath;
  if (!shotPath && typeof variant?.screenshotPath === 'string') shotPath = variant.screenshotPath;
  if (!shotPath) {
    console.warn(
      '[vamp/judge] no screenshot path provided — SKIPPING judge; ranking on heuristics (degraded, not silent).',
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
        const v = await oneVote(backend, model, prompt, shotPath, exec);
        votes.push(v);
        backendUsable = true;
      } catch (err: any) {
        console.warn(
          `[vamp/judge] ${backend} panelist ${i + 1}/${panel} failed: ${err?.message ?? err}`,
        );
        votes.push(null);
        // If the very first vote failed because the backend is unavailable
        // (ENOENT / auth / non-JSON), don't waste the rest of the panel — move on.
        if (!backendUsable && i === 0) break;
      }
    }

    const valid = votes.filter((v) => v && typeof v.pass === 'boolean');
    if (valid.length === 0) {
      console.warn(`[vamp/judge] backend "${backend}" produced no usable votes — trying next backend if any.`);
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
    '[vamp/judge] no usable judge backend (tried: ' +
      chain.join(', ') +
      ') — ranking on heuristics only (degraded, not silent).',
  );
  return { skipped: true, degraded: true, reason: 'no usable backend', votes: [] };
}

export default { runJudge };
