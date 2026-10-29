#!/usr/bin/env -S bun --no-install
// The engine as the evaluation harness's retrieval-generative baseline:
//
//     bun evaluate_baselines.ts --generator engine/decide.ts [--agent-evidence FILE]
//
// It reads one eval-generator-request/1 on stdin (the question's rule IDs, the allowed options, and the context the
// harness retrieved) and asks the engine's pinned upstream for one typed answer, with the same configuration as
// engine/serve.ts (BLUEPRINT_ENGINE_UPSTREAM_URL, _UPSTREAM_MODEL, _UPSTREAM_KEY_FILE, _TIMEOUT_SECS, _MANIFEST,
// _RULES). It writes {decision, allowed_options, rule_ids, model_version, usage} on stdout. The harness, not this
// file, judges the answer: an answer outside the typed contract counts as invalid, never as allow.
//
// model_version is `ENGINE+UPSTREAM_MODEL@INDEX12`, the same string engine/client_conformance.ts records, so the
// harness can tell whether client evidence ran on the model it is judging. Each answer is one upstream call, which
// is reported as a provider call: the frozen cost gate leaves a paid call `unsupported` until a price is set.
import * as path from "node:path";
import { BLUEPRINT, checkUpstreamApproved, EngineError, loadManifest, releaseIndex } from "./core.ts";
import { readSecret } from "./serve.ts";
import { OpenAIUpstream } from "./upstream.ts";

export const modelVersion = (engine: string, upstreamModel: string, indexSha: string) => `${engine}+${upstreamModel}@${indexSha.slice(0, 12)}`;

interface GeneratorRequest {
  format: string;
  task: string;
  question_rule_ids: string[];
  allowed_options: string[];
  context: { kind: string; id: string; file: string; deprecated: boolean; text: string }[];
}

export function decisionPrompt(req: GeneratorRequest): string {
  const ctx = req.context.length === 0 ? "No context was retrieved." : req.context.map((r) => `[${r.id}]${r.deprecated ? " (deprecated)" : ""} ${r.text}`).join("\n\n");
  return [
    "Task: bounded action judgment over Blueprint rules.",
    `The question names these rules: ${req.question_rule_ids.join(", ")}.`,
    `Allowed decisions: ${req.allowed_options.join(", ")}. Answer insufficient_context when a fact you need is missing; never invent one.`,
    'Answer with one JSON object and nothing else: {"decision": "<one allowed decision>", "rule_ids": ["<IDs you relied on>"]}.',
    "Context:",
    ctx,
  ].join("\n");
}

export async function decide(req: GeneratorRequest, env: Record<string, string | undefined> = process.env) {
  const need = (k: string) => {
    const v = env[k];
    if (!v) throw new Error(`${k} is required`);
    return v;
  };
  const manifest = loadManifest(env.BLUEPRINT_ENGINE_MANIFEST ?? path.join(BLUEPRINT, "engine", "engine.json"));
  const index = releaseIndex(env.BLUEPRINT_ENGINE_RULES ?? BLUEPRINT);
  const keyFile = env.BLUEPRINT_ENGINE_UPSTREAM_KEY_FILE;
  // The decision prompt carries rule text too, so the same approval rule applies.
  checkUpstreamApproved(need("BLUEPRINT_ENGINE_UPSTREAM_URL"), manifest);
  const backend = new OpenAIUpstream({ baseUrl: need("BLUEPRINT_ENGINE_UPSTREAM_URL"), model: need("BLUEPRINT_ENGINE_UPSTREAM_MODEL"), key: keyFile ? readSecret(keyFile, "BLUEPRINT_ENGINE_UPSTREAM_KEY_FILE") : null });
  const version = modelVersion(manifest.engine, backend.model, index.sha256);
  // The harness already retrieved the context, so the call goes straight to the upstream with it. No tool is
  // offered and no client turn exists: the request is the prompt alone. The bound stays under the harness's own.
  const timeoutMs = Math.min(25, Number(env.BLUEPRINT_ENGINE_TIMEOUT_SECS ?? 25)) * 1000;
  const out = await backend.complete(
    { model: manifest.engine, system: [decisionPrompt(req)], turns: [{ role: "user", blocks: [{ type: "text", text: "Decide." }] }], tools: [], tool_choice: { type: "none" }, parallel_tool_calls: false, max_tokens: 256, sampling: { temperature: 0 } },
    AbortSignal.timeout(timeoutMs),
  );
  const text = out.blocks.filter((b) => b.type === "text").map((b) => (b as { text: string }).text).join("");
  let answer: { decision?: unknown; rule_ids?: unknown } = {};
  try {
    answer = JSON.parse(text.replace(/^```(?:json)?\s*|\s*```$/g, ""));
  } catch {
    answer = { decision: null, rule_ids: [] };
  }
  return {
    decision: answer.decision,
    allowed_options: req.allowed_options,
    rule_ids: Array.isArray(answer.rule_ids) ? answer.rule_ids : [],
    model_version: version,
    usage: { provider_calls: 1, input_tokens: out.usage.input_tokens, output_tokens: out.usage.output_tokens },
  };
}

if (import.meta.main) {
  try {
    const req = JSON.parse(await Bun.stdin.text()) as GeneratorRequest;
    if (req.format !== "eval-generator-request/1") throw new Error(`format ${req.format}`);
    process.stdout.write(JSON.stringify(await decide(req)));
  } catch (e) {
    console.error(`engine/decide.ts: ${e instanceof EngineError ? `${e.kind}: ` : ""}${(e as Error).message}`);
    process.exit(1);
  }
}
