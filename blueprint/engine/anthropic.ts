// SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: this adapter (254 lines) is
// kept only if blueprint/docs/decisions.md names a consumer for it; otherwise delete this file, the /v1/messages route
// and import in serve.ts, and its tests.
// The Anthropic Messages adapter (`POST /v1/messages`, also with `?beta=true`), for Claude Code through
// `ANTHROPIC_BASE_URL` (docs/client-compatibility.md). It parses top-level `system`, content blocks, tools, and
// `tool_choice` into the core's request, and serializes the answer as Messages JSON or the ordered typed SSE events
// (`message_start`, content block events, `message_delta`, `message_stop`). A field or beta the engine cannot
// honour is refused with an Anthropic error body, never dropped.
import { type Block, EngineError, type EngineAnswer, type EngineRequest, type ErrorKind, newId, STATUS, type ToolChoice, type Turn } from "./core.ts";

export const ANTHROPIC_VERSION = "2023-06-01";

/** Top-level fields accepted. Any other is refused by name. */
const ACCEPTED = new Set([
  "model",
  "messages",
  "system",
  "max_tokens",
  "tools",
  "tool_choice",
  "stream",
  "temperature",
  "top_p",
  "top_k",
  "stop_sequences",
  "metadata",
  "thinking",
  "context_management",
  "output_config",
]);

/**
 * Beta flags accepted in `anthropic-beta`. Each one either changes nothing this engine serves, or gates a request
 * field the parser refuses on its own when the request uses it. Any other flag is refused by name.
 */
export const ACCEPTED_BETAS = new Set([
  "claude-code-20250219",
  "interleaved-thinking-2025-05-14",
  "fine-grained-tool-streaming-2025-05-14",
  "prompt-caching-scope-2026-01-05",
  "context-management-2025-06-27",
  "token-efficient-tools-2025-02-19",
  "oauth-2025-04-20",
  "effort-2025-11-24",
  "mid-conversation-tool-changes-2026-07-01",
  "thinking-token-count-2026-05-13",
]);

const bad = (message: string, param = "body") => new EngineError("invalid_request", message, param);

/** Block keys that change nothing the engine serves: prompt caching is not offered, so cache hints are inert. */
const INERT_BLOCK_KEYS = new Set(["cache_control", "citations"]);

function checkKeys(block: Record<string, unknown>, allowed: string[], where: string) {
  for (const k of Object.keys(block)) if (!allowed.includes(k) && !INERT_BLOCK_KEYS.has(k)) throw bad(`${where}: field ${k} is not supported`);
}

function resultText(content: unknown, where: string): string {
  if (content === undefined || content === null) return "";
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) throw bad(`${where}: tool_result content must be a string or text blocks`);
  return content
    .map((c: Record<string, unknown>) => {
      if (c?.type === "text" && typeof c.text === "string") return c.text;
      throw bad(`${where}: tool_result block type ${JSON.stringify(c?.type)} is not supported; only text is`);
    })
    .join("\n");
}

export interface ParsedMessages {
  request: EngineRequest;
  stream: boolean;
}

export function checkHeaders(headers: Headers): void {
  const v = headers.get("anthropic-version");
  if (v !== null && v !== ANTHROPIC_VERSION) throw bad(`anthropic-version ${v} is not supported; use ${ANTHROPIC_VERSION}`, "anthropic-version");
  const betas = (headers.get("anthropic-beta") ?? "")
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  const unknown = betas.filter((b) => !ACCEPTED_BETAS.has(b));
  if (unknown.length > 0) throw bad(`anthropic-beta ${unknown.join(", ")} is not supported by this engine`, "anthropic-beta");
}

export function parseMessages(body: unknown): ParsedMessages {
  if (body === null || typeof body !== "object" || Array.isArray(body)) throw bad("the body must be a JSON object");
  const b = body as Record<string, unknown>;
  for (const k of Object.keys(b)) if (!ACCEPTED.has(k)) throw bad(`field ${k} is not supported by this engine`, k);
  if (typeof b.model !== "string" || b.model === "") throw bad("model is required", "model");
  if (!Number.isInteger(b.max_tokens) || (b.max_tokens as number) < 1) throw bad("max_tokens must be a positive integer", "max_tokens");
  if (!Array.isArray(b.messages) || b.messages.length === 0) throw bad("messages must be a non-empty array", "messages");
  // Thinking: `disabled`, or `adaptive`, which leaves thinking to the model. This engine's model never thinks, so
  // both mean the same answer. `enabled` asks for thinking the engine cannot give, so it is refused.
  const thinking = b.thinking as { type?: unknown } | undefined;
  if (thinking !== undefined && thinking?.type !== "disabled" && thinking?.type !== "adaptive") throw bad("extended thinking is not supported by this engine", "thinking");
  // Context editing that clears thinking blocks is inert here: the engine never emits one. Any other edit would
  // change the context the model sees, so it is refused.
  const cm = b.context_management as { edits?: { type?: unknown }[] } | undefined;
  if (cm !== undefined) {
    if (!Array.isArray(cm?.edits) || Object.keys(cm).some((k) => k !== "edits")) throw bad("context_management is not valid", "context_management");
    const other = cm.edits.filter((e) => typeof e?.type !== "string" || !e.type.startsWith("clear_thinking_"));
    if (other.length > 0) throw bad(`context_management edit ${JSON.stringify(other[0]?.type)} is not supported by this engine`, "context_management");
  }
  // Effort is a hint with no upstream equivalent; it is accepted and not forwarded. A structured output format
  // would change what a valid answer is, so it is refused.
  const oc = b.output_config as Record<string, unknown> | undefined;
  if (oc !== undefined) {
    const other = Object.keys(oc ?? {}).filter((k) => k !== "effort");
    if (other.length > 0) throw bad(`output_config.${other[0]} is not supported by this engine`, "output_config");
  }

  const system: string[] = [];
  if (typeof b.system === "string") system.push(b.system);
  else if (Array.isArray(b.system)) {
    b.system.forEach((s: Record<string, unknown>, i: number) => {
      if (s?.type !== "text" || typeof s.text !== "string") throw bad(`system[${i}]: only text blocks are supported`, "system");
      checkKeys(s, ["type", "text"], `system[${i}]`);
      system.push(s.text);
    });
  } else if (b.system !== undefined) throw bad("system must be a string or text blocks", "system");

  const parsed: Turn[] = b.messages.map((m: Record<string, unknown>, i: number) => {
    const where = `messages[${i}]`;
    if (m?.role !== "user" && m?.role !== "assistant" && m?.role !== "system") throw bad(`${where}: role must be user, assistant, or system`, "messages");
    checkKeys(m, ["role", "content"], where);
    const role = m.role as Turn["role"];
    if (typeof m.content === "string") return { role, blocks: [{ type: "text", text: m.content }] };
    if (!Array.isArray(m.content)) throw bad(`${where}: content must be a string or an array of blocks`, "messages");
    const blocks: Block[] = m.content.map((c: Record<string, unknown>, j: number) => {
      const at = `${where}.content[${j}]`;
      switch (c?.type) {
        case "text":
          if (typeof c.text !== "string") throw bad(`${at}: text is required`, "messages");
          checkKeys(c, ["type", "text"], at);
          return { type: "text", text: c.text };
        case "tool_use":
          if (role !== "assistant") throw bad(`${at}: tool_use belongs to an assistant turn`, "messages");
          if (typeof c.id !== "string" || typeof c.name !== "string" || c.input === null || typeof c.input !== "object" || Array.isArray(c.input))
            throw bad(`${at}: tool_use needs id, name, and an object input`, "messages");
          checkKeys(c, ["type", "id", "name", "input"], at);
          return { type: "tool_use", id: c.id, name: c.name, input: c.input as Record<string, unknown> };
        case "tool_result":
          if (role !== "user") throw bad(`${at}: tool_result belongs to a user turn`, "messages");
          if (typeof c.tool_use_id !== "string") throw bad(`${at}: tool_result needs tool_use_id`, "messages");
          checkKeys(c, ["type", "tool_use_id", "content", "is_error"], at);
          return { type: "tool_result", tool_use_id: c.tool_use_id, content: resultText(c.content, at), is_error: c.is_error === true };
        default:
          throw bad(`${at}: content block type ${JSON.stringify(c?.type)} is not supported by this engine`, "messages");
      }
    });
    return { role, blocks };
  });
  // Consecutive turns of one role are one turn, as the Messages API treats them.
  const turns: Turn[] = [];
  for (const t of parsed) {
    const last = turns[turns.length - 1];
    if (last && last.role === t.role) last.blocks.push(...t.blocks);
    else turns.push({ role: t.role, blocks: [...t.blocks] });
  }

  const tools = (b.tools ?? []) as Record<string, unknown>[];
  if (!Array.isArray(tools)) throw bad("tools must be an array", "tools");
  const defs = tools.map((t, i) => {
    if (t?.type !== undefined && t.type !== "custom") throw bad(`tools[${i}]: tool type ${JSON.stringify(t.type)} is not supported; only client tools are`, "tools");
    if (typeof t.name !== "string") throw bad(`tools[${i}]: name is required`, "tools");
    for (const k of Object.keys(t)) if (!["type", "name", "description", "input_schema", "cache_control"].includes(k)) throw bad(`tools[${i}]: field ${k} is not supported`, "tools");
    if (t.input_schema === null || typeof t.input_schema !== "object") throw bad(`tools[${i}]: input_schema is required`, "tools");
    return { name: t.name, description: typeof t.description === "string" ? t.description : "", parameters: t.input_schema as Record<string, unknown> };
  });

  let choice: ToolChoice = { type: defs.length > 0 ? "auto" : "none" };
  let parallel = true;
  const tc = b.tool_choice as Record<string, unknown> | undefined;
  if (tc !== undefined) {
    if (tc?.type === "auto" || tc?.type === "any" || tc?.type === "none") choice = { type: tc.type };
    else if (tc?.type === "tool" && typeof tc.name === "string") choice = { type: "tool", name: tc.name };
    else throw bad("tool_choice is not valid", "tool_choice");
    parallel = tc.disable_parallel_tool_use !== true;
  }
  const stop = b.stop_sequences as unknown;
  if (stop !== undefined && !(Array.isArray(stop) && stop.every((s) => typeof s === "string"))) throw bad("stop_sequences must be an array of strings", "stop_sequences");

  return {
    request: {
      model: b.model,
      system,
      turns,
      tools: defs,
      tool_choice: choice,
      parallel_tool_calls: parallel,
      max_tokens: b.max_tokens as number,
      sampling: {
        temperature: typeof b.temperature === "number" ? b.temperature : undefined,
        top_p: typeof b.top_p === "number" ? b.top_p : undefined,
        stop: stop as string[] | undefined,
      },
    },
    stream: b.stream === true,
  };
}

const STOP = { stop: "end_turn", tool_use: "tool_use", length: "max_tokens" } as const;

function content(a: EngineAnswer) {
  return a.blocks
    .filter((b) => b.type === "text" || b.type === "tool_use")
    .map((b) => (b.type === "text" ? { type: "text", text: b.text } : { type: "tool_use", id: (b as { id: string }).id, name: (b as { name: string }).name, input: (b as { input: unknown }).input }));
}

export function messageJSON(a: EngineAnswer, model: string): Record<string, unknown> {
  return {
    id: newId("msg_"),
    type: "message",
    role: "assistant",
    model,
    content: content(a),
    stop_reason: STOP[a.finish],
    stop_sequence: null,
    usage: { input_tokens: a.usage.input_tokens, output_tokens: a.usage.output_tokens },
  };
}

/** The answer as the Messages streaming contract's ordered events. */
export function messageSSE(a: EngineAnswer, model: string): string {
  const ev = (type: string, data: Record<string, unknown>) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`;
  let out = ev("message_start", {
    message: { id: newId("msg_"), type: "message", role: "assistant", model, content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: a.usage.input_tokens, output_tokens: 0 } },
  });
  content(a).forEach((c, index) => {
    if (c.type === "text") {
      out += ev("content_block_start", { index, content_block: { type: "text", text: "" } });
      out += ev("content_block_delta", { index, delta: { type: "text_delta", text: c.text } });
    } else {
      out += ev("content_block_start", { index, content_block: { type: "tool_use", id: c.id, name: c.name, input: {} } });
      out += ev("content_block_delta", { index, delta: { type: "input_json_delta", partial_json: JSON.stringify(c.input) } });
    }
    out += ev("content_block_stop", { index });
  });
  out += ev("message_delta", { delta: { stop_reason: STOP[a.finish], stop_sequence: null }, usage: { output_tokens: a.usage.output_tokens } });
  return out + ev("message_stop", {});
}

const TYPE: Record<ErrorKind, string> = {
  invalid_request: "invalid_request_error",
  context_length: "invalid_request_error",
  authentication: "authentication_error",
  not_found: "not_found_error",
  request_too_large: "request_too_large",
  cancelled: "invalid_request_error",
  upstream: "api_error",
  timeout: "api_error",
};

export function messageError(e: EngineError): Response {
  return Response.json({ type: "error", error: { type: TYPE[e.kind], message: e.message } }, { status: STATUS[e.kind] });
}
