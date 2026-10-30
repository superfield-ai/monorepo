// The OpenAI Chat Completions adapter (`POST /v1/chat/completions`), for OpenCode's `@ai-sdk/openai-compatible`
// provider (docs/client-compatibility.md). It parses into the core's request and serializes the core's answer as
// Chat Completions JSON or `data:` SSE chunks ending in `[DONE]`. A field the engine cannot honour is refused with
// an OpenAI error body, never dropped.
import { type Block, EngineError, type EngineAnswer, type EngineRequest, type ErrorKind, newId, STATUS, type ToolChoice, type Turn } from "./core.ts";

/** Top-level fields accepted. Any other field is refused by name (docs/client-compatibility.md, capability matrix). */
const ACCEPTED = new Set([
  "model",
  "messages",
  "tools",
  "tool_choice",
  "parallel_tool_calls",
  "stream",
  "stream_options",
  "max_tokens",
  "max_completion_tokens",
  "temperature",
  "top_p",
  "stop",
  "seed",
  "user",
]);

const bad = (message: string, param: string) => new EngineError("invalid_request", message, param);

function textOf(content: unknown, where: string): string {
  if (content === null || content === undefined) return "";
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) throw bad(`${where}: content must be a string or an array of parts`, "messages");
  return content
    .map((p: { type?: unknown; text?: unknown }) => {
      if (p?.type === "text" && typeof p.text === "string") return p.text;
      throw bad(`${where}: content part type ${JSON.stringify(p?.type)} is not supported; only text parts are`, "messages");
    })
    .join("");
}

export interface ParsedChat {
  request: EngineRequest;
  stream: boolean;
  includeUsage: boolean;
}

export function parseChat(body: unknown): ParsedChat {
  if (body === null || typeof body !== "object" || Array.isArray(body)) throw bad("the body must be a JSON object", "body");
  const b = body as Record<string, unknown>;
  for (const k of Object.keys(b)) if (!ACCEPTED.has(k)) throw bad(`field ${k} is not supported by this engine`, k);
  if (typeof b.model !== "string" || b.model === "") throw bad("model is required", "model");
  if (!Array.isArray(b.messages) || b.messages.length === 0) throw bad("messages must be a non-empty array", "messages");

  const system: string[] = [];
  const turns: Turn[] = [];
  const push = (role: Turn["role"], block: Block) => {
    const last = turns[turns.length - 1];
    if (last && last.role === role) last.blocks.push(block);
    else turns.push({ role, blocks: [block] });
  };
  b.messages.forEach((m: Record<string, unknown>, i: number) => {
    const where = `messages[${i}]`;
    if (m === null || typeof m !== "object") throw bad(`${where} must be an object`, "messages");
    switch (m.role) {
      case "system":
      case "developer":
        if (turns.length === 0) system.push(textOf(m.content, where));
        else push("system", { type: "text", text: textOf(m.content, where) });
        break;
      case "user":
        push("user", { type: "text", text: textOf(m.content, where) });
        break;
      case "assistant": {
        const text = textOf(m.content, where);
        const calls = m.tool_calls ?? [];
        if (!Array.isArray(calls)) throw bad(`${where}: tool_calls must be an array`, "messages");
        if (text !== "" || calls.length === 0) push("assistant", { type: "text", text });
        for (const c of calls as { id?: unknown; type?: unknown; function?: { name?: unknown; arguments?: unknown } }[]) {
          if (c?.type !== "function" || typeof c.id !== "string" || typeof c.function?.name !== "string")
            throw bad(`${where}: each tool call needs an id, type function, and a function name`, "messages");
          let input: unknown;
          try {
            input = JSON.parse(typeof c.function.arguments === "string" && c.function.arguments !== "" ? c.function.arguments : "{}");
          } catch {
            throw bad(`${where}: tool call ${c.id} arguments are not JSON`, "messages");
          }
          if (input === null || typeof input !== "object" || Array.isArray(input)) throw bad(`${where}: tool call ${c.id} arguments must be a JSON object`, "messages");
          push("assistant", { type: "tool_use", id: c.id, name: c.function.name, input: input as Record<string, unknown> });
        }
        break;
      }
      case "tool":
        if (typeof m.tool_call_id !== "string") throw bad(`${where}: a tool message needs tool_call_id`, "messages");
        push("user", { type: "tool_result", tool_use_id: m.tool_call_id, content: textOf(m.content, where), is_error: false });
        break;
      default:
        throw bad(`${where}: role ${JSON.stringify(m.role)} is not supported`, "messages");
    }
  });

  const tools = (b.tools ?? []) as { type?: unknown; function?: { name?: unknown; description?: unknown; parameters?: unknown; strict?: unknown } }[];
  if (!Array.isArray(tools)) throw bad("tools must be an array", "tools");
  const defs = tools.map((t, i) => {
    if (t?.type !== "function" || typeof t.function?.name !== "string") throw bad(`tools[${i}]: only function tools are supported`, "tools");
    if (t.function.strict === true) throw bad(`tools[${i}]: strict schema adherence is not supported`, "tools");
    const parameters = (t.function.parameters ?? { type: "object", properties: {} }) as Record<string, unknown>;
    return { name: t.function.name, description: typeof t.function.description === "string" ? t.function.description : "", parameters };
  });

  let choice: ToolChoice = { type: defs.length > 0 ? "auto" : "none" };
  const tc = b.tool_choice;
  if (tc === "auto" || tc === "none") choice = { type: tc };
  else if (tc === "required") choice = { type: "any" };
  else if (tc && typeof tc === "object") {
    const name = (tc as { function?: { name?: unknown } }).function?.name;
    if (typeof name !== "string") throw bad("tool_choice must name a function", "tool_choice");
    choice = { type: "tool", name };
  } else if (tc !== undefined) throw bad("tool_choice is not valid", "tool_choice");

  const max = b.max_completion_tokens ?? b.max_tokens;
  if (max !== undefined && (!Number.isInteger(max) || (max as number) < 1)) throw bad("max_tokens must be a positive integer", "max_tokens");
  const stop = b.stop === undefined || b.stop === null ? undefined : typeof b.stop === "string" ? [b.stop] : (b.stop as string[]);
  if (stop && !(Array.isArray(stop) && stop.every((s) => typeof s === "string"))) throw bad("stop must be a string or an array of strings", "stop");
  const so = b.stream_options as { include_usage?: unknown } | undefined;

  return {
    request: {
      model: b.model,
      system,
      turns,
      tools: defs,
      tool_choice: choice,
      parallel_tool_calls: b.parallel_tool_calls !== false,
      max_tokens: (max as number | undefined) ?? null,
      sampling: {
        temperature: typeof b.temperature === "number" ? b.temperature : undefined,
        top_p: typeof b.top_p === "number" ? b.top_p : undefined,
        stop,
        seed: typeof b.seed === "number" ? b.seed : undefined,
      },
    },
    stream: b.stream === true,
    includeUsage: so?.include_usage === true,
  };
}

const FINISH = { stop: "stop", tool_use: "tool_calls", length: "length" } as const;

function toolCalls(a: EngineAnswer) {
  return (a.blocks.filter((x) => x.type === "tool_use") as Extract<Block, { type: "tool_use" }>[]).map((c) => ({
    id: c.id,
    type: "function" as const,
    function: { name: c.name, arguments: JSON.stringify(c.input) },
  }));
}

const fingerprint = (a: EngineAnswer) => `bp_${a.provenance.index_sha256.slice(0, 16)}`;
const usageOf = (a: EngineAnswer) => ({
  prompt_tokens: a.usage.input_tokens,
  completion_tokens: a.usage.output_tokens,
  total_tokens: a.usage.input_tokens + a.usage.output_tokens,
});

export function chatJSON(a: EngineAnswer, model: string): Record<string, unknown> {
  const text = a.blocks.filter((x) => x.type === "text").map((x) => (x as { text: string }).text).join("");
  const calls = toolCalls(a);
  const message: Record<string, unknown> = { role: "assistant", content: text === "" && calls.length > 0 ? null : text };
  if (calls.length > 0) message.tool_calls = calls;
  return {
    id: newId("chatcmpl-"),
    object: "chat.completion",
    created: Math.floor(Date.now() / 1000),
    model,
    system_fingerprint: fingerprint(a),
    choices: [{ index: 0, message, finish_reason: FINISH[a.finish], logprobs: null }],
    usage: usageOf(a),
  };
}

/** The answer as Chat Completions SSE chunks: role, text, one chunk per tool call, the finish, usage, `[DONE]`. */
export function chatSSE(a: EngineAnswer, model: string, includeUsage: boolean): string {
  const id = newId("chatcmpl-");
  const created = Math.floor(Date.now() / 1000);
  const chunk = (delta: Record<string, unknown>, finish: string | null) =>
    `data: ${JSON.stringify({ id, object: "chat.completion.chunk", created, model, system_fingerprint: fingerprint(a), choices: [{ index: 0, delta, finish_reason: finish, logprobs: null }] })}\n\n`;
  let out = chunk({ role: "assistant", content: "" }, null);
  for (const b of a.blocks) if (b.type === "text" && b.text !== "") out += chunk({ content: b.text }, null);
  toolCalls(a).forEach((c, index) => {
    out += chunk({ tool_calls: [{ index, id: c.id, type: "function", function: { name: c.function.name, arguments: c.function.arguments } }] }, null);
  });
  out += chunk({}, FINISH[a.finish]);
  if (includeUsage) out += `data: ${JSON.stringify({ id, object: "chat.completion.chunk", created, model, choices: [], usage: usageOf(a) })}\n\n`;
  return `${out}data: [DONE]\n\n`;
}

const TYPE: Record<ErrorKind, string> = {
  invalid_request: "invalid_request_error",
  context_length: "invalid_request_error",
  authentication: "authentication_error",
  not_found: "invalid_request_error",
  request_too_large: "invalid_request_error",
  cancelled: "invalid_request_error",
  upstream: "server_error",
  timeout: "server_error",
};
const CODE: Partial<Record<ErrorKind, string>> = {
  context_length: "context_length_exceeded",
  not_found: "model_not_found",
  authentication: "invalid_api_key",
  request_too_large: "request_too_large",
  timeout: "timeout",
  upstream: "upstream_error",
};

export function chatError(e: EngineError): Response {
  return Response.json({ error: { message: e.message, type: TYPE[e.kind], param: e.param, code: CODE[e.kind] ?? null } }, { status: STATUS[e.kind] });
}
