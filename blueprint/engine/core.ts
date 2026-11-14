// The Blueprint engine's protocol-neutral core: one normalized agent request in, one grounded answer out.
//
// docs/research-program.md ("Serving architecture" and "Engine baseline") and docs/client-compatibility.md are
// canonical. In short:
//
//   - Both client adapters (engine/openai.ts, engine/anthropic.ts) parse into `EngineRequest` and serialize an
//     `EngineAnswer`. Neither talks to the model. An adapter may refuse a field only with a protocol-correct error;
//     it never drops one that changes the request's meaning.
//   - The core checks the conversation (every tool call has exactly one result, in the next turn), retrieves rule
//     records for the latest user text from the pinned release index, puts them in front of the conversation as a
//     grounding message, and calls the pinned upstream model through an OpenAI-compatible API (engine/upstream.ts).
//   - The index holds only the release's own rule and check records. No tenant data is indexed, and the engine keeps
//     no conversation state between requests, so one caller's turns never reach another caller's context.
//   - Usage is the upstream's measured token counts. An upstream answer without them is a failure, never a guess.
//   - Cancellation is the request's AbortSignal: a client that disconnects aborts the upstream call.
import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import { buildIndex, checkRecords, type ContextRecord, type Index, retrieve, ruleRecords } from "../evaluate_baselines.ts";

export const BLUEPRINT = path.resolve(import.meta.dir, "..");

// ---------------------------------------------------------------------------------------------------------------
// The normalized request and answer

export type Block =
  | { type: "text"; text: string }
  | { type: "tool_use"; id: string; name: string; input: Record<string, unknown> }
  | { type: "tool_result"; tool_use_id: string; content: string; is_error: boolean };

/** A `system` turn is an instruction inside the conversation (Claude Code sends them); it holds only text. */
export interface Turn {
  role: "user" | "assistant" | "system";
  blocks: Block[];
}

export interface ToolDef {
  name: string;
  description: string;
  parameters: Record<string, unknown>;
}

export type ToolChoice = { type: "auto" } | { type: "none" } | { type: "any" } | { type: "tool"; name: string };

export interface EngineRequest {
  model: string;
  system: string[];
  turns: Turn[];
  tools: ToolDef[];
  tool_choice: ToolChoice;
  parallel_tool_calls: boolean;
  max_tokens: number | null;
  /** Sampling settings passed to the upstream unchanged. */
  sampling: { temperature?: number; top_p?: number; stop?: string[]; seed?: number };
}

export type Finish = "stop" | "tool_use" | "length";

export interface Usage {
  input_tokens: number;
  output_tokens: number;
}

export interface Provenance {
  engine: string;
  upstream_model: string;
  index_sha256: string;
  rule_ids: string[];
}

export interface EngineAnswer {
  blocks: Block[];
  finish: Finish;
  usage: Usage;
  provenance: Provenance;
}

export type ErrorKind =
  | "invalid_request"
  | "authentication"
  | "not_found"
  | "request_too_large"
  | "context_length"
  | "upstream"
  | "timeout"
  | "cancelled";

/** A refusal or failure. Each adapter maps the kind to its protocol's status and error body. */
export class EngineError extends Error {
  constructor(
    readonly kind: ErrorKind,
    message: string,
    readonly param: string | null = null,
  ) {
    super(message);
  }
}

export const STATUS: Record<ErrorKind, number> = {
  invalid_request: 400,
  context_length: 400,
  authentication: 401,
  not_found: 404,
  request_too_large: 413,
  cancelled: 499,
  upstream: 502,
  timeout: 504,
};

// ---------------------------------------------------------------------------------------------------------------
// The pinned manifest

/**
 * engine/engine.json: what this engine is. `tuning` is null for the baseline. A tuned engine must name a Platform
 * model record (`POST /v1/models/train`) trained on an admitted dataset under live, unwithdrawn rights, and the
 * evaluation report whose failed gate justified tuning. Anything else refuses to start.
 */
export interface Manifest {
  format: "blueprint-engine/1";
  engine: string;
  architecture: string;
  retrieval: { method: "lexical"; k: number };
  /**
   * Remote upstreams an owner decision approved under a no-disclosure agreement. Grounding sends rule text to the
   * upstream, and Blueprint rule text is never disclosed (blueprint/LICENSE, LICENSE.md, docs/scope.md, and
   * "Licensing" in the root's docs/engineering-strategy.md). Empty until such a decision is recorded.
   */
  approved_upstreams: string[];
  tuning: null | {
    platform_model: { model_id: string; dataset_id: string; run_type: string; status: string; rights_verification: string };
    measured_gap: { evaluation_digest: string; gate: string };
  };
}

export function manifestRefusals(m: Manifest): string[] {
  const out: string[] = [];
  if (m.format !== "blueprint-engine/1") out.push(`invalid_manifest: format ${m.format}`);
  if (typeof m.engine !== "string" || !/^[A-Za-z0-9._-]{1,64}$/.test(m.engine)) out.push("invalid_manifest: engine id");
  if (m.retrieval?.method !== "lexical" || !Number.isInteger(m.retrieval?.k) || m.retrieval.k < 1) out.push("invalid_manifest: retrieval");
  if (!Array.isArray(m.approved_upstreams) || !m.approved_upstreams.every((u) => typeof u === "string" && u.startsWith("https://")))
    out.push("invalid_manifest: approved_upstreams must be a list of https URLs");
  if (m.tuning !== null) {
    const pm = m.tuning?.platform_model;
    if (!pm || typeof pm.model_id !== "string" || typeof pm.dataset_id !== "string") out.push("tuning_without_admitted_dataset: no Platform model record");
    else if (pm.rights_verification !== "live_unwithdrawn_grant" || pm.status !== "valid")
      out.push(`tuning_rights_not_effective: model ${pm.model_id} was trained with rights verification ${pm.rights_verification}`);
    const gap = m.tuning?.measured_gap;
    if (!gap || !/^[0-9a-f]{64}$/.test(String(gap.evaluation_digest)) || typeof gap.gate !== "string")
      out.push("tuning_without_measured_gap: no evaluation report names the gate tuning closes");
  }
  return out;
}

/** Plain http on 127.0.0.1, localhost, or [::1]: an upstream on this host, so no rule text leaves it. */
export function isLoopback(url: string): boolean {
  try {
    const u = new URL(url);
    return u.protocol === "http:" && (u.hostname === "127.0.0.1" || u.hostname === "localhost" || u.hostname === "[::1]");
  } catch {
    return false;
  }
}

const normalizeUrl = (u: string) => u.trim().replace(/\/+$/, "");

/**
 * Grounding puts Blueprint rule text in the upstream prompt, and rule text is never disclosed. So the upstream must
 * be on loopback, or listed in the manifest's `approved_upstreams`. Anything else refuses by name.
 */
export function checkUpstreamApproved(baseUrl: string, m: Manifest): void {
  if (isLoopback(baseUrl)) return;
  if (m.approved_upstreams.map(normalizeUrl).includes(normalizeUrl(baseUrl))) return;
  throw new Error(
    `upstream_not_approved: ${baseUrl} is not on loopback and not in the manifest's approved_upstreams. Grounding sends Blueprint rule text to the upstream, and rule text is never disclosed; a remote upstream needs an owner decision approving it under a no-disclosure agreement`,
  );
}

export function loadManifest(file: string): Manifest {
  const m = JSON.parse(fs.readFileSync(file, "utf8")) as Manifest;
  const refusals = manifestRefusals(m);
  if (refusals.length > 0) throw new Error(`engine manifest ${file} refused: ${refusals.join("; ")}`);
  return m;
}

// ---------------------------------------------------------------------------------------------------------------
// The pinned index

/** The release's rule and check records, indexed together. Only release data: no tenant source is ever indexed. */
export function releaseIndex(rulesRoot = BLUEPRINT): Index {
  const rules = ruleRecords(rulesRoot, "release");
  // A missing or empty rules/ yields no records (pyGlob returns [] on ENOENT). An engine on an empty release answers
  // ungrounded and cites nothing, so it refuses to start instead (SUITE-8).
  if (rules.length === 0) throw new Error(`no_rule_records: ${rulesRoot} holds no release rule records, so the engine has nothing to ground on`);
  return buildIndex([...checkRecords(path.join(rulesRoot, "retired_terms.yaml")), ...rules]);
}

/** The latest user turn's own words: its text blocks, not tool output. */
export function queryOf(turns: Turn[]): string {
  for (let i = turns.length - 1; i >= 0; i--) {
    if (turns[i].role !== "user") continue;
    const text = turns[i].blocks.filter((b) => b.type === "text").map((b) => (b as { text: string }).text);
    if (text.length > 0) return text.join("\n");
  }
  return "";
}

/**
 * Grounding sends rule text to the upstream, and a caller may learn rule IDs only (blueprint/docs/decisions.md, "Rule
 * text a caller may learn"). So the model's reply is filtered: any run of WITHHOLD_WORDS or more consecutive words
 * copied from a rule the prompt carried is replaced with RULE_TEXT_WITHHELD (SUITE-7).
 */
export const WITHHOLD_WORDS = 8;
export const RULE_TEXT_WITHHELD = "[rule text withheld]";
export function groundingText(index: Index, records: ContextRecord[]): string {
  const head = [
    `Blueprint grounding. Release index sha256:${index.sha256}.`,
    "Use these Blueprint rules where they apply, and cite each rule you rely on by its ID in square brackets.",
    "If none of them applies, say so instead of citing one. Never invent a rule ID.",
  ];
  if (records.length === 0) return [...head, "No rule matched this request."].join("\n");
  return [...head, ...records.map((r) => `[${r.id}]${r.deprecated ? " (deprecated)" : ""} ${r.text}`)].join("\n\n");
}

// Words compare without case or punctuation, so a copied run cannot slip past on a comma or a full stop.
const words = (t: string) =>
  [...t.matchAll(/\S+/g)]
    .map((m) => ({ w: m[0].toLowerCase().replace(/[^\p{L}\p{N}]/gu, ""), start: m.index as number, end: (m.index as number) + m[0].length }))
    .filter((x) => x.w !== "");

/** Replace every run of WITHHOLD_WORDS or more words that a rule in `records` contains, in `text`. */
export function withholdRuleText(text: string, records: ContextRecord[]): string {
  const shingles = new Set<string>();
  for (const r of records) {
    const ws = words(r.text).map((x) => x.w);
    for (let i = 0; i + WITHHOLD_WORDS <= ws.length; i++) shingles.add(ws.slice(i, i + WITHHOLD_WORDS).join(" "));
  }
  if (shingles.size === 0) return text;
  const ws = words(text);
  const hidden = new Array<boolean>(ws.length).fill(false);
  for (let i = 0; i + WITHHOLD_WORDS <= ws.length; i++) {
    if (shingles.has(ws.slice(i, i + WITHHOLD_WORDS).map((x) => x.w).join(" "))) for (let j = i; j < i + WITHHOLD_WORDS; j++) hidden[j] = true;
  }
  let out = "";
  let at = 0;
  for (let i = 0; i < ws.length; ) {
    if (!hidden[i]) {
      i++;
      continue;
    }
    let j = i;
    while (j < ws.length && hidden[j]) j++;
    out += text.slice(at, ws[i].start) + RULE_TEXT_WITHHELD;
    at = ws[j - 1].end;
    i = j;
  }
  return out + text.slice(at);
}

// ---------------------------------------------------------------------------------------------------------------
// Checks every adapter's output must pass

/**
 * Every assistant tool call is answered by exactly one tool result in the very next turn, and every tool result
 * answers a call from the turn before it. A request that breaks this lost or invented a tool turn on the way in, so
 * the engine refuses it rather than continue a conversation whose meaning changed.
 */
export function checkToolTurns(turns: Turn[]): void {
  const seen = new Set<string>();
  for (let i = 0; i < turns.length; i++) {
    const t = turns[i];
    const results = t.blocks.filter((b) => b.type === "tool_result") as Extract<Block, { type: "tool_result" }>[];
    const calls = t.blocks.filter((b) => b.type === "tool_use") as Extract<Block, { type: "tool_use" }>[];
    if (t.role !== "user" && results.length > 0) throw new EngineError("invalid_request", `turn ${i}: a ${t.role} turn holds a tool result`, "messages");
    if (t.role !== "assistant" && calls.length > 0) throw new EngineError("invalid_request", `turn ${i}: a ${t.role} turn holds a tool call`, "messages");
    for (const c of calls) {
      if (seen.has(c.id)) throw new EngineError("invalid_request", `turn ${i}: tool call id ${c.id} is used twice`, "messages");
      seen.add(c.id);
    }
    const prev = i > 0 ? turns[i - 1] : null;
    const asked = new Set(prev && prev.role === "assistant" ? prev.blocks.filter((b) => b.type === "tool_use").map((b) => (b as { id: string }).id) : []);
    for (const r of results) {
      if (!asked.has(r.tool_use_id)) throw new EngineError("invalid_request", `turn ${i}: tool result ${r.tool_use_id} answers no tool call in the turn before it`, "messages");
    }
    if (calls.length > 0) {
      const next = turns[i + 1];
      const answered = new Set(next && next.role === "user" ? next.blocks.filter((b) => b.type === "tool_result").map((b) => (b as { tool_use_id: string }).tool_use_id) : []);
      const missing = calls.map((c) => c.id).filter((id) => !answered.has(id));
      if (missing.length > 0) throw new EngineError("invalid_request", `turn ${i}: tool call ${missing.join(", ")} has no tool result in the next turn`, "messages");
    }
  }
}

export function checkRequest(req: EngineRequest, modelId: string, contextTokens: number): void {
  if (req.model !== modelId) throw new EngineError("not_found", `model ${JSON.stringify(req.model)} is not served here; the model is ${modelId}`, "model");
  if (req.turns.length === 0) throw new EngineError("invalid_request", "the request holds no message", "messages");
  checkToolTurns(req.turns);
  if (req.turns[req.turns.length - 1].role === "assistant")
    throw new EngineError("invalid_request", "the last message must come from the user or a tool; a prefilled assistant turn is not supported", "messages");
  if (!req.turns.some((t) => t.role === "user")) throw new EngineError("invalid_request", "the request holds no user message", "messages");
  const names = new Set<string>();
  for (const t of req.tools) {
    if (!/^[A-Za-z0-9_.:-]{1,128}$/.test(t.name)) throw new EngineError("invalid_request", `tool name ${JSON.stringify(t.name)} is invalid`, "tools");
    if (names.has(t.name)) throw new EngineError("invalid_request", `tool ${t.name} is defined twice`, "tools");
    names.add(t.name);
  }
  if (req.tool_choice.type === "tool" && !names.has(req.tool_choice.name))
    throw new EngineError("invalid_request", `tool_choice names an undefined tool ${req.tool_choice.name}`, "tool_choice");
  if ((req.tool_choice.type === "any" || req.tool_choice.type === "tool") && req.tools.length === 0)
    throw new EngineError("invalid_request", "tool_choice requires a tool but none is defined", "tool_choice");
  const estimate = estimateTokens(req);
  if (estimate > contextTokens)
    throw new EngineError("context_length", `the request is about ${estimate} tokens, over this engine's context limit of ${contextTokens}`, "messages");
}

/** A conservative token estimate (4 bytes a token) used only to refuse an oversized request before the upstream. */
export function estimateTokens(req: EngineRequest): number {
  return Math.ceil(Buffer.byteLength(JSON.stringify([req.system, req.turns, req.tools])) / 4);
}

// ---------------------------------------------------------------------------------------------------------------
// The engine

/** The pinned model the engine calls. engine/upstream.ts holds the OpenAI-compatible implementation. */
export interface Backend {
  readonly model: string;
  complete(req: EngineRequest, signal: AbortSignal): Promise<{ blocks: Block[]; finish: Finish; usage: Usage }>;
}

export interface EngineConfig {
  manifest: Manifest;
  modelId: string;
  index: Index;
  backend: Backend;
  contextTokens: number;
  timeoutMs: number;
}

export const newId = (prefix: string) => `${prefix}${crypto.randomBytes(12).toString("hex")}`;

export class Engine {
  /** Counters a test or operator can read: requests answered, refused, cancelled, and upstream calls. */
  readonly stats = { answered: 0, refused: 0, cancelled: 0, upstream_calls: 0 };

  constructor(readonly config: EngineConfig) {}

  async answer(req: EngineRequest, signal: AbortSignal): Promise<EngineAnswer> {
    try {
      checkRequest(req, this.config.modelId, this.config.contextTokens);
    } catch (e) {
      this.stats.refused++;
      throw e;
    }
    const records = retrieve(this.config.index, [queryOf(req.turns)], this.config.manifest.retrieval.k);
    const grounded: EngineRequest = { ...req, system: [groundingText(this.config.index, records), ...req.system] };
    if (signal.aborted) {
      this.stats.cancelled++;
      throw new EngineError("cancelled", "the client cancelled the request");
    }
    const timeout = AbortSignal.timeout(this.config.timeoutMs);
    const both = AbortSignal.any([signal, timeout]);
    this.stats.upstream_calls++;
    try {
      const out = await this.config.backend.complete(grounded, both);
      this.stats.answered++;
      const blocks = out.blocks.map((b) => (b.type === "text" ? { ...b, text: withholdRuleText(b.text, records) } : b));
      return {
        ...out,
        blocks,
        provenance: {
          engine: this.config.manifest.engine,
          upstream_model: this.config.backend.model,
          index_sha256: this.config.index.sha256,
          rule_ids: records.map((r) => r.id),
        },
      };
    } catch (e) {
      if (signal.aborted) {
        this.stats.cancelled++;
        throw new EngineError("cancelled", "the client cancelled the request");
      }
      if (timeout.aborted) throw new EngineError("timeout", `the upstream model did not answer within ${this.config.timeoutMs} ms`);
      if (e instanceof EngineError) throw e;
      throw new EngineError("upstream", `the upstream model call failed: ${(e as Error).message}`);
    }
  }
}
