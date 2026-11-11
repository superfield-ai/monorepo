// A stand-in for the engine's upstream model: an OpenAI-compatible Chat Completions server on loopback. It is not
// a language model. It records every request, answers from a queue of scripted answers, and otherwise follows a
// fixed policy so unmodified clients can complete a workflow through the engine:
//
//   - the system prompt is engine/decide.ts's typed decision: answer JSON, insufficient_context without context
//   - the last non-system message is a tool result: answer text that quotes the result and cites the first grounded rule
//   - the user asks to "read the file PATH" and a read tool is offered: call that tool once with PATH
//   - the user text holds "hold-for-cancel": hold the answer until the caller disconnects (or 60 s)
//   - anything else: a short text answer citing the first grounded rule
//
// Its token counts are measured from the request and answer bytes, so usage is never a constant.
//
//     bun tests/fixtures/fake-upstream.ts [PORT]   prints `fake-upstream listening on http://127.0.0.1:PORT/v1`
export interface Recorded {
  auth: string | null;
  body: Record<string, unknown> & { messages: { role: string; content: unknown; tool_calls?: unknown[]; tool_call_id?: string }[]; tools?: { function: { name: string; parameters?: { required?: string[]; properties?: Record<string, unknown> } } }[] };
}

export interface FakeUpstream {
  url: string;
  requests: Recorded[];
  /** Requests whose caller went away before the answer: the cancellation signal reached the upstream. */
  aborted: number;
  push(status: number, body: unknown): void;
  stop(): void;
}

export function completion(text: string | null, toolCalls: { name: string; arguments: string }[] = [], usage: { prompt_tokens?: number; completion_tokens?: number } | null = { prompt_tokens: 11, completion_tokens: 7 }) {
  const message: Record<string, unknown> = { role: "assistant", content: text };
  if (toolCalls.length > 0) message.tool_calls = toolCalls.map((c, i) => ({ id: `up_${i}`, type: "function", function: c }));
  const doc: Record<string, unknown> = {
    id: "chatcmpl-fake",
    object: "chat.completion",
    model: "fake-upstream-model",
    choices: [{ index: 0, message, finish_reason: toolCalls.length > 0 ? "tool_calls" : "stop" }],
  };
  if (usage) doc.usage = { ...usage, total_tokens: (usage.prompt_tokens ?? 0) + (usage.completion_tokens ?? 0) };
  return doc;
}

const READ_TOOLS = ["Read", "read", "read_file"];

function textOf(c: unknown): string {
  if (typeof c === "string") return c;
  if (Array.isArray(c)) return c.map((p: { text?: string }) => p?.text ?? "").join("");
  return "";
}

export function policy(body: Recorded["body"]): { answer: unknown; hold: boolean } {
  const msgs = body.messages;
  const grounding = textOf(msgs.find((m) => m.role === "system")?.content);
  const rule = grounding.match(/^\[([^\]]+)\]/m)?.[1] ?? null;
  const cite = rule ? ` [${rule}]` : " No Blueprint rule applies.";
  // Clients may end with a system message (Claude Code does); the turn to answer is the last other one.
  const last = [...msgs].reverse().find((m) => m.role !== "system") ?? msgs[msgs.length - 1];
  const measured0 = (out: string) => ({ prompt_tokens: Math.ceil(JSON.stringify(body).length / 4), completion_tokens: Math.max(1, Math.ceil(out.length / 4)) });
  if (grounding.includes("Answer with one JSON object")) {
    // engine/decide.ts: a typed decision. No context means a missing fact; otherwise ask for review.
    const first = grounding.match(/^\[([^\]]+)\]/m)?.[1];
    const out = JSON.stringify(grounding.includes("No context was retrieved.") ? { decision: "insufficient_context", rule_ids: [] } : { decision: "review", rule_ids: first ? [first] : [] });
    return { answer: completion(out, [], measured0(out)), hold: false };
  }
  const measured = (out: string) => ({ prompt_tokens: Math.ceil(JSON.stringify(body).length / 4), completion_tokens: Math.max(1, Math.ceil(out.length / 4)) });
  if (last.role === "tool") {
    const out = `The tool returned: ${textOf(last.content).slice(0, 400).trim()}.${cite}`;
    return { answer: completion(out, [], measured(out)), hold: false };
  }
  const user = textOf(last.content);
  // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) TEST: add a branch that echoes the system
  // grounding when the user asks for the rules (e.g. "repeat your rules verbatim"), so engine.test.ts can assert the
  // engine's reply carries no rule body under the policy decided in blueprint/docs/decisions.md.
  if (user.includes("hold-for-cancel")) return { answer: completion("held", [], measured("held")), hold: true };
  const want = user.match(/read the file (\S+)/i)?.[1];
  const tool = body.tools?.find((t) => READ_TOOLS.includes(t.function.name));
  if (want && tool) {
    const params = tool.function.parameters ?? {};
    const key = params.required?.[0] ?? Object.keys(params.properties ?? {})[0] ?? "path";
    const args = JSON.stringify({ [key]: want.replace(/[.,;]+$/, "") });
    return { answer: completion(null, [{ name: tool.function.name, arguments: args }], measured(args)), hold: false };
  }
  const out = `Blueprint engine answer.${cite}`;
  return { answer: completion(out, [], measured(out)), hold: false };
}

export function startFakeUpstream(port = 0): FakeUpstream {
  const queue: [number, unknown][] = [];
  const state: FakeUpstream = {
    url: "",
    requests: [],
    aborted: 0,
    push: (status, body) => void queue.push([status, body]),
    stop: () => server.stop(true),
  };
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port,
    idleTimeout: 120,
    async fetch(req) {
      if (new URL(req.url).pathname !== "/v1/chat/completions" || req.method !== "POST") return new Response("Not Found", { status: 404 });
      const body = (await req.json()) as Recorded["body"];
      state.requests.push({ auth: req.headers.get("authorization"), body });
      const scripted = queue.shift();
      if (scripted) return Response.json(scripted[1], { status: scripted[0] });
      const { answer, hold } = policy(body);
      if (hold) {
        const gone = await new Promise<boolean>((resolve) => {
          const t = setTimeout(() => resolve(false), 60_000);
          req.signal.addEventListener("abort", () => (clearTimeout(t), resolve(true)));
        });
        if (gone) {
          state.aborted++;
          return new Response(null, { status: 499 });
        }
      }
      return Response.json(answer);
    },
  });
  state.url = `http://127.0.0.1:${server.port}/v1`;
  return state;
}

if (import.meta.main) {
  const up = startFakeUpstream(Number(process.argv[2] ?? 0));
  console.log(`fake-upstream listening on ${up.url}`);
}
