#!/usr/bin/env -S bun --no-install
// The Blueprint engine server: one replaceable, pinned, retrieval-grounded engine behind both client adapters.
//
//     bun engine/serve.ts
//
// Routes (docs/client-compatibility.md):
//   POST /v1/chat/completions      OpenAI Chat adapter (OpenCode)
//   POST /v1/messages[?beta=true]  Anthropic Messages adapter (Claude Code)
//   GET  /v1/models                model discovery, in a shape both clients read
//   GET  /v1/engine                the pinned manifest, index digest, and upstream model
//   HEAD /api/hello                Claude Code's startup probe
// Anything else answers 404. Every /v1 route needs the bearer token (`Authorization: Bearer` or `x-api-key`).
//
// Configuration, all from the environment. A missing required value refuses to start:
//   BLUEPRINT_ENGINE_API_KEY_FILE      the token clients present; the file must not be readable by group or others
//   BLUEPRINT_ENGINE_UPSTREAM_URL      the pinned model's OpenAI-compatible base URL, ending in /v1. It must be on
//                                      loopback or in the manifest's approved_upstreams, or the server refuses to
//                                      start with upstream_not_approved: grounding sends rule text, which is never
//                                      disclosed
//   BLUEPRINT_ENGINE_UPSTREAM_MODEL    the pinned upstream model ID
//   BLUEPRINT_ENGINE_UPSTREAM_KEY_FILE the upstream key file; required unless the upstream is plain http on loopback
//   BLUEPRINT_ENGINE_MODEL_ID          the model ID clients select (default: the manifest's engine)
//   BLUEPRINT_ENGINE_MANIFEST          the manifest (default engine/engine.json)
//   BLUEPRINT_ENGINE_RULES             the Blueprint release to index (default: this checkout's blueprint/)
// SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) DOC: the pin becomes required: reword the next line to
// "the index must have this digest or the server refuses to start; required", and add that zero rule records refuse to start.
//   BLUEPRINT_ENGINE_INDEX_SHA256      when set, the index must have this digest or the server refuses to start
//   BLUEPRINT_ENGINE_TIMEOUT_SECS      one upstream call's bound, 1 to 240 (default 60)
//   BLUEPRINT_ENGINE_CONTEXT_TOKENS    the context limit a request is refused over (default 200000)
//   BLUEPRINT_ENGINE_MAX_BODY_BYTES    the largest request body (default 8 MiB)
//   BLUEPRINT_ENGINE_HOST / _PORT      where to listen (default 127.0.0.1, port 8000)
//   BLUEPRINT_ENGINE_TRACE_FILE        when set, append a redacted trace line per request (no credential, no text)
// On start it prints one line, `blueprint-engine listening on http://HOST:PORT index sha256:...`.
import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
// SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: drop this import, the /v1/messages
// route, and the anthropic-version error branch if blueprint/docs/decisions.md names no consumer.
import { checkHeaders, messageError, messageJSON, messageSSE, parseMessages } from "./anthropic.ts";
import { BLUEPRINT, checkUpstreamApproved, Engine, EngineError, type EngineConfig, isLoopback, loadManifest, releaseIndex } from "./core.ts";
import { chatError, chatJSON, chatSSE, parseChat } from "./openai.ts";
import { OpenAIUpstream } from "./upstream.ts";

export interface ServerOptions {
  engine: Engine;
  token: string;
  maxBodyBytes: number;
  /** When set, one redacted JSON line per request: path, headers without credentials, top-level fields, status. */
  traceFile?: string;
  hostname?: string;
  port?: number;
}

/** Read a secret file, refusing one that group or others can read. */
export function readSecret(file: string, name: string): string {
  const st = fs.statSync(file);
  if ((st.mode & 0o077) !== 0) throw new Error(`${name} ${file} is readable by group or others; chmod 600 it`);
  const v = fs.readFileSync(file, "utf8").trim();
  if (v === "") throw new Error(`${name} ${file} is empty`);
  return v;
}

export function configFromEnv(env: Record<string, string | undefined> = process.env): {
  config: EngineConfig;
  token: string;
  maxBodyBytes: number;
  host: string;
  port: number;
  traceFile?: string;
} {
  const need = (k: string) => {
    const v = env[k];
    if (!v) throw new Error(`${k} is required`);
    return v;
  };
  const token = readSecret(need("BLUEPRINT_ENGINE_API_KEY_FILE"), "BLUEPRINT_ENGINE_API_KEY_FILE");
  const baseUrl = need("BLUEPRINT_ENGINE_UPSTREAM_URL");
  if (!/^https?:\/\//.test(baseUrl)) throw new Error("BLUEPRINT_ENGINE_UPSTREAM_URL must be an http(s) URL");
  const manifest = loadManifest(env.BLUEPRINT_ENGINE_MANIFEST ?? path.join(BLUEPRINT, "engine", "engine.json"));
  checkUpstreamApproved(baseUrl, manifest);
  if (baseUrl.startsWith("http:") && !isLoopback(baseUrl)) throw new Error("BLUEPRINT_ENGINE_UPSTREAM_URL must use https unless it is on loopback");
  const keyFile = env.BLUEPRINT_ENGINE_UPSTREAM_KEY_FILE;
  if (!keyFile && !isLoopback(baseUrl)) throw new Error("BLUEPRINT_ENGINE_UPSTREAM_KEY_FILE is required for a remote upstream");
  const upstreamModel = need("BLUEPRINT_ENGINE_UPSTREAM_MODEL");
  // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) EDIT: refuse to start (throw `no_rule_records`) when
  // the index holds zero rule records (a missing or empty rules/ yields none today), and make
  // BLUEPRINT_ENGINE_INDEX_SHA256 required: throw `index_not_pinned` when it is unset, not only when it differs (SUITE-8).
  // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) TEST: `the engine exits non-zero on an empty rules
  // directory` in tests/engine.test.ts; the defeat run restores the empty fallback and shows the engine serves with zero rules.
  const index = releaseIndex(env.BLUEPRINT_ENGINE_RULES ?? BLUEPRINT);
  const pin = env.BLUEPRINT_ENGINE_INDEX_SHA256;
  if (pin && pin !== index.sha256) throw new Error(`index_not_pinned: the release index is sha256:${index.sha256}, not the pinned sha256:${pin}`);
  const num = (k: string, dflt: number, lo: number, hi: number) => {
    const v = env[k] === undefined ? dflt : Number(env[k]);
    if (!Number.isInteger(v) || v < lo || v > hi) throw new Error(`${k} must be an integer from ${lo} to ${hi}`);
    return v;
  };
  const timeoutSecs = num("BLUEPRINT_ENGINE_TIMEOUT_SECS", 60, 1, 240);
  return {
    config: {
      manifest,
      modelId: env.BLUEPRINT_ENGINE_MODEL_ID ?? manifest.engine,
      index,
      backend: new OpenAIUpstream({ baseUrl, model: upstreamModel, key: keyFile ? readSecret(keyFile, "BLUEPRINT_ENGINE_UPSTREAM_KEY_FILE") : null }),
      contextTokens: num("BLUEPRINT_ENGINE_CONTEXT_TOKENS", 200_000, 1_000, 10_000_000),
      timeoutMs: timeoutSecs * 1000,
    },
    token,
    maxBodyBytes: num("BLUEPRINT_ENGINE_MAX_BODY_BYTES", 8 * 1024 * 1024, 1024, 64 * 1024 * 1024),
    host: env.BLUEPRINT_ENGINE_HOST ?? "127.0.0.1",
    traceFile: env.BLUEPRINT_ENGINE_TRACE_FILE,
    port: num("BLUEPRINT_ENGINE_PORT", 8000, 0, 65535),
  };
}

function presented(req: Request): string | null {
  const auth = req.headers.get("authorization");
  if (auth?.startsWith("Bearer ")) return auth.slice(7).trim();
  return req.headers.get("x-api-key");
}

const same = (a: string, b: string) => {
  const x = crypto.createHash("sha256").update(a).digest();
  const y = crypto.createHash("sha256").update(b).digest();
  return crypto.timingSafeEqual(x, y);
};

/** Body fields a trace keeps whole: settings, never conversation text. */
const INLINE_FIELDS = new Set(["model", "stream", "max_tokens", "tool_choice", "thinking", "context_management", "output_config", "stream_options", "temperature", "top_p", "parallel_tool_calls"]);
const REDACTED_HEADERS = new Set(["authorization", "x-api-key", "cookie"]);

/** What a trace keeps of a request: never a credential, and of the body only its shape, not its text. */
export function traceLine(req: Request, body: unknown, status: number, error: string | null): string {
  const headers = Object.fromEntries([...req.headers].filter(([k]) => !REDACTED_HEADERS.has(k.toLowerCase())));
  const b = body && typeof body === "object" && !Array.isArray(body) ? (body as Record<string, unknown>) : null;
  const shape = b
    ? Object.fromEntries(
        Object.entries(b).map(([k, v]) => [k, INLINE_FIELDS.has(k) ? v : Array.isArray(v) ? `array(${v.length})` : typeof v === "object" && v !== null ? `object{${Object.keys(v).join(",")}}` : typeof v]),
      )
    : null;
  const blocks = b && Array.isArray(b.messages) ? [...new Set(b.messages.flatMap((m: { role?: string; content?: unknown; tool_calls?: unknown }) => (Array.isArray(m?.content) ? m.content.map((c: { type?: string }) => `${m.role}:${c?.type}`) : [`${m?.role}:${typeof m?.content}`]).concat(m?.tool_calls ? [`${m.role}:tool_calls`] : [])))] : [];
  const tools = b && Array.isArray(b.tools) ? b.tools.map((t: { name?: string; type?: string; function?: { name?: string } }) => t?.name ?? t?.function?.name ?? t?.type) : [];
  return JSON.stringify({ at: new Date().toISOString(), method: req.method, path: new URL(req.url).pathname + new URL(req.url).search, headers, body: shape, blocks, tools, status, error });
}

async function readBody(req: Request, max: number): Promise<unknown> {
  const len = Number(req.headers.get("content-length") ?? "0");
  if (len > max) throw new EngineError("request_too_large", `the request body is over ${max} bytes`);
  const bytes = new Uint8Array(await req.arrayBuffer());
  if (bytes.byteLength > max) throw new EngineError("request_too_large", `the request body is over ${max} bytes`);
  try {
    return JSON.parse(new TextDecoder().decode(bytes));
  } catch {
    throw new EngineError("invalid_request", "the body is not JSON", "body");
  }
}

const sse = (body: string) => new Response(body, { headers: { "content-type": "text/event-stream; charset=utf-8", "cache-control": "no-cache" } });

export function handler(opts: ServerOptions) {
  const { engine } = opts;
  const model = engine.config.modelId;
  const provenance = (a: { provenance: { engine: string; index_sha256: string; upstream_model: string; rule_ids: string[] } }) => ({
    "blueprint-engine": a.provenance.engine,
    "blueprint-index-sha256": a.provenance.index_sha256,
    "blueprint-upstream-model": a.provenance.upstream_model,
    "blueprint-rule-ids": a.provenance.rule_ids.join(","),
  });
  const withHeaders = (r: Response, h: Record<string, string>) => {
    for (const [k, v] of Object.entries(h)) r.headers.set(k, v);
    return r;
  };

  const inner = async (req: Request, seen: { body: unknown }): Promise<Response> => {
    const url = new URL(req.url);
    // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: drop the `anthropic` flag and
    // the messageError branch of `fail` (always chatError) if decisions.md names no consumer for the Anthropic adapter.
    const anthropic = url.pathname === "/v1/messages" || url.pathname.startsWith("/v1/messages/") || req.headers.has("anthropic-version");
    const fail = (e: EngineError) => (anthropic ? messageError(e) : chatError(e));
    if (url.pathname === "/api/hello" && (req.method === "HEAD" || req.method === "GET")) return new Response(null, { status: 200 });
    if (!url.pathname.startsWith("/v1/")) return new Response("Not Found", { status: 404 });
    const tok = presented(req);
    if (tok === null || !same(tok, opts.token)) return fail(new EngineError("authentication", "missing or invalid API key"));
    try {
      if (url.pathname === "/v1/models" && req.method === "GET") {
        const created = 0;
        return Response.json({
          object: "list",
          data: [{ id: model, object: "model", type: "model", display_name: `Blueprint engine ${model}`, created, created_at: new Date(created).toISOString(), owned_by: "superfield" }],
          has_more: false,
          first_id: model,
          last_id: model,
        });
      }
      if (url.pathname === "/v1/engine" && req.method === "GET") {
        return Response.json({
          format: "blueprint-engine-status/1",
          model,
          manifest: engine.config.manifest,
          index_sha256: engine.config.index.sha256,
          index_records: engine.config.index.records.length,
          upstream_model: engine.config.backend.model,
          stats: engine.stats,
        });
      }
      if (url.pathname === "/v1/chat/completions" && req.method === "POST") {
        seen.body = await readBody(req, opts.maxBodyBytes);
        const parsed = parseChat(seen.body);
        // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) EDIT: decision pending (blueprint/docs/decisions.md):
        // if a caller may learn rule IDs only, filter `a` here (and in /v1/messages below) so no reply reproduces a rule
        // body beyond a length bound; the model output is returned unfiltered today (SUITE-7).
        const a = await engine.answer(parsed.request, req.signal);
        const r = parsed.stream ? sse(chatSSE(a, model, parsed.includeUsage)) : Response.json(chatJSON(a, model));
        return withHeaders(r, provenance(a));
      }
      if (url.pathname === "/v1/messages" && req.method === "POST") {
        checkHeaders(req.headers);
        seen.body = await readBody(req, opts.maxBodyBytes);
        const parsed = parseMessages(seen.body);
        // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) EDIT: decision pending: same rule-body filter as
        // /v1/chat/completions; this Anthropic route stays only if decisions.md names a consumer for anthropic.ts.
        const a = await engine.answer(parsed.request, req.signal);
        const r = parsed.stream ? sse(messageSSE(a, model)) : Response.json(messageJSON(a, model));
        return withHeaders(r, provenance(a));
      }
      return fail(new EngineError("not_found", `${req.method} ${url.pathname} is not served by this engine`, null));
    } catch (e) {
      if (e instanceof EngineError) return fail(e);
      return fail(new EngineError("upstream", `internal error: ${(e as Error).message}`));
    }
  };
  return async (req: Request): Promise<Response> => {
    const seen: { body: unknown } = { body: null };
    const res = await inner(req, seen);
    if (opts.traceFile) {
      let error: string | null = null;
      if (res.status >= 400) error = await res.clone().text();
      fs.appendFileSync(opts.traceFile, `${traceLine(req, seen.body, res.status, error)}\n`);
    }
    return res;
  };
}

export function serve(opts: ServerOptions) {
  return Bun.serve({
    hostname: opts.hostname ?? "127.0.0.1",
    port: opts.port ?? 0,
    // One upstream call may take the whole timeout before the first byte; the idle bound must outlast it.
    idleTimeout: Math.min(255, Math.ceil(opts.engine.config.timeoutMs / 1000) + 15),
    // Bun's own refusal has no protocol body, so its bound sits above ours and readBody answers first.
    maxRequestBodySize: opts.maxBodyBytes * 4,
    fetch: handler(opts),
  });
}

if (import.meta.main) {
  let c: ReturnType<typeof configFromEnv>;
  try {
    c = configFromEnv();
  } catch (e) {
    console.error(`blueprint-engine: refused to start: ${(e as Error).message}`);
    process.exit(2);
  }
  const engine = new Engine(c.config);
  const server = serve({ engine, token: c.token, maxBodyBytes: c.maxBodyBytes, hostname: c.host, port: c.port, traceFile: c.traceFile });
  console.log(`blueprint-engine listening on http://${server.hostname}:${server.port} index sha256:${c.config.index.sha256}`);
  for (const sig of ["SIGINT", "SIGTERM"] as const) process.on(sig, () => (server.stop(true), process.exit(0)));
}
