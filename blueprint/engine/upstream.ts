// The engine's pinned model: one OpenAI-compatible Chat Completions endpoint, named by configuration.
//
// The upstream is configuration, not code, as for Dave (platform/docs/onboarding.md section 3): a base URL, a
// pinned model ID, and a key file. It is called without streaming. The adapters stream the finished answer in
// their own protocol. Tool calls keep the IDs the engine mints, so the next turn's tool results match them.
import { type Backend, type Block, EngineError, type EngineRequest, type Finish, isLoopback, newId, type Usage } from "./core.ts";

/** Hosts that never go through a proxy: a loopback upstream is on this machine, and its prompt holds rule text. */
export const LOOPBACK_HOSTS = ["127.0.0.1", "localhost", "::1", "[::1]"];

/**
 * bun's fetch sends even a loopback request through HTTP_PROXY / HTTPS_PROXY unless NO_PROXY names the host (bun
 * 1.3.14 and 1.4.4; in 1.3.14 node:http does too). A CI lane or sandbox that sets a proxy and an empty NO_PROXY
 * (flowd's `apply_granted_capabilities`, ctl/crates/flowd/src/server.rs, and ctl/crates/sandbox/src/egress.rs)
 * would then send a loopback upstream's prompt, which holds Blueprint rule text, to the proxy. So this process adds
 * the loopback hosts to NO_PROXY and no_proxy, keeping what is already there. bun reads them on every request.
 */
export function keepLoopbackDirect(env: Record<string, string | undefined> = process.env): void {
  for (const name of ["NO_PROXY", "no_proxy"]) {
    const have = (env[name] ?? "").split(",").map((h) => h.trim()).filter(Boolean);
    const add = LOOPBACK_HOSTS.filter((h) => !have.includes(h));
    if (add.length > 0) env[name] = [...have, ...add].join(",");
  }
}
keepLoopbackDirect();

export interface UpstreamConfig {
  baseUrl: string;
  model: string;
  key: string | null;
}

type OpenAIMessage =
  | { role: "system" | "user"; content: string }
  | { role: "assistant"; content: string | null; tool_calls?: { id: string; type: "function"; function: { name: string; arguments: string } }[] }
  | { role: "tool"; tool_call_id: string; content: string };

/** The normalized request as OpenAI Chat messages. Every block maps to one message part; nothing is dropped. */
export function toOpenAIMessages(req: EngineRequest): OpenAIMessage[] {
  const out: OpenAIMessage[] = req.system.map((s) => ({ role: "system", content: s }));
  for (const t of req.turns) {
    if (t.role === "system") {
      out.push({ role: "system", content: t.blocks.map((b) => (b as { text: string }).text).join("\n") });
      continue;
    }
    if (t.role === "assistant") {
      const text = t.blocks.filter((b) => b.type === "text").map((b) => (b as { text: string }).text).join("");
      const calls = t.blocks.filter((b) => b.type === "tool_use") as Extract<Block, { type: "tool_use" }>[];
      const msg: OpenAIMessage = { role: "assistant", content: text === "" && calls.length > 0 ? null : text };
      if (calls.length > 0) msg.tool_calls = calls.map((c) => ({ id: c.id, type: "function", function: { name: c.name, arguments: JSON.stringify(c.input) } }));
      out.push(msg);
      continue;
    }
    // A user turn: tool results first (they answer the previous assistant turn), then the user's own text.
    for (const b of t.blocks) {
      if (b.type === "tool_result") out.push({ role: "tool", tool_call_id: b.tool_use_id, content: b.is_error ? `Error: ${b.content}` : b.content });
    }
    const text = t.blocks.filter((b) => b.type === "text").map((b) => (b as { text: string }).text);
    if (text.length > 0) out.push({ role: "user", content: text.join("\n") });
  }
  return out;
}

export function upstreamBody(req: EngineRequest, model: string): Record<string, unknown> {
  const body: Record<string, unknown> = { model, messages: toOpenAIMessages(req), stream: false };
  if (req.tools.length > 0) {
    body.tools = req.tools.map((t) => ({ type: "function", function: { name: t.name, description: t.description, parameters: t.parameters } }));
    const c = req.tool_choice;
    body.tool_choice = c.type === "any" ? "required" : c.type === "tool" ? { type: "function", function: { name: c.name } } : c.type;
    if (!req.parallel_tool_calls) body.parallel_tool_calls = false;
  }
  if (req.max_tokens !== null) body.max_tokens = req.max_tokens;
  const s = req.sampling;
  if (s.temperature !== undefined) body.temperature = s.temperature;
  if (s.top_p !== undefined) body.top_p = s.top_p;
  if (s.stop !== undefined && s.stop.length > 0) body.stop = s.stop;
  if (s.seed !== undefined) body.seed = s.seed;
  return body;
}

/** Parse one upstream completion. Missing usage, unparseable tool arguments, or no choice is an upstream failure. */
export function parseUpstream(doc: unknown): { blocks: Block[]; finish: Finish; usage: Usage } {
  const d = doc as {
    choices?: { message?: { content?: unknown; tool_calls?: { function?: { name?: unknown; arguments?: unknown } }[] }; finish_reason?: unknown }[];
    usage?: { prompt_tokens?: unknown; completion_tokens?: unknown };
  };
  const choice = d?.choices?.[0];
  if (!choice?.message) throw new EngineError("upstream", "the upstream answer holds no choice");
  const input = d.usage?.prompt_tokens;
  const output = d.usage?.completion_tokens;
  if (!Number.isInteger(input) || !Number.isInteger(output)) throw new EngineError("upstream", "the upstream answer reports no token usage");
  const blocks: Block[] = [];
  const content = choice.message.content;
  if (typeof content === "string" && content !== "") blocks.push({ type: "text", text: content });
  for (const call of choice.message.tool_calls ?? []) {
    const name = call.function?.name;
    if (typeof name !== "string" || name === "") throw new EngineError("upstream", "the upstream named a tool call without a name");
    let args: unknown;
    try {
      args = JSON.parse(typeof call.function?.arguments === "string" && call.function.arguments !== "" ? call.function.arguments : "{}");
    } catch {
      throw new EngineError("upstream", `the upstream gave tool ${name} arguments that are not JSON`);
    }
    if (args === null || typeof args !== "object" || Array.isArray(args)) throw new EngineError("upstream", `the upstream gave tool ${name} arguments that are not a JSON object`);
    blocks.push({ type: "tool_use", id: newId("call_"), name, input: args as Record<string, unknown> });
  }
  const hasCalls = blocks.some((b) => b.type === "tool_use");
  const finish: Finish = hasCalls ? "tool_use" : choice.finish_reason === "length" ? "length" : "stop";
  return { blocks, finish, usage: { input_tokens: input as number, output_tokens: output as number } };
}

export class OpenAIUpstream implements Backend {
  readonly model: string;
  constructor(private readonly cfg: UpstreamConfig) {
    this.model = cfg.model;
  }

  async complete(req: EngineRequest, signal: AbortSignal) {
    // Checked on every call, so nothing that resets the environment later can route rule text to a proxy.
    if (isLoopback(this.cfg.baseUrl)) keepLoopbackDirect();
    const headers: Record<string, string> = { "content-type": "application/json" };
    if (this.cfg.key) headers.authorization = `Bearer ${this.cfg.key}`;
    // The approved set is the configured base URL alone (checkUpstreamApproved at startup), so a redirect would send
    // the body, which carries rule text, to a destination nobody approved. redirect: "error" fails the call before
    // a second request is made. The 3xx check below is the same refusal if a runtime hands one back anyway.
    const redirectRefusal = (detail: string) => new EngineError("upstream", `the upstream answered with a redirect and the engine refuses to follow it (${detail}), because the target is not an approved upstream`);
    let res: Response;
    try {
      res = await fetch(`${this.cfg.baseUrl.replace(/\/$/, "")}/chat/completions`, {
        method: "POST",
        headers,
        body: JSON.stringify(upstreamBody(req, this.cfg.model)),
        signal,
        redirect: "error",
      });
    } catch (e) {
      const m = e instanceof Error ? `${e.name} ${e.message} ${String((e as { code?: unknown }).code ?? "")}` : String(e);
      if (!signal.aborted && /redirect/i.test(m)) throw redirectRefusal("redirect refused");
      throw e;
    }
    if (res.status >= 300 && res.status < 400) throw redirectRefusal(String(res.status));
    const text = await res.text();
    if (!res.ok) throw new EngineError("upstream", `the upstream answered ${res.status}`);
    let doc: unknown;
    try {
      doc = JSON.parse(text);
    } catch {
      throw new EngineError("upstream", "the upstream answer is not JSON");
    }
    return parseUpstream(doc);
  }
}
