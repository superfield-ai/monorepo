#!/usr/bin/env -S bun --no-install
// The coding-agent conformance run: unmodified, installed Claude Code and OpenCode CLIs through the engine's
// workflows (docs/client-compatibility.md, "Conformance gate"), recorded as evidence the harness reads with
// `--agent-evidence`.
//
//     bun engine/client_conformance.ts --out FILE [--claude PATH] [--opencode PATH] [--work DIR]
//
// It starts the scripted fake upstream (tests/fixtures/fake-upstream.ts) and the engine server as a real process,
// then drives each CLI through: startup, text, multi_turn, streaming, cancellation, tool_round_trip, errors, and
// recovery. Each workflow is judged from the CLI's own output and exit status and from the engine's redacted
// request trace. The upstream is not a language model, so the evidence's model_version names it: the harness
// counts this evidence as protocol compatibility only, never as a pass for a real model.
//
// The CLIs run in scratch homes, never the user's: Claude Code gets its own CLAUDE_CONFIG_DIR and a bearer token
// through ANTHROPIC_AUTH_TOKEN; OpenCode gets its own XDG directories and an opencode.json naming the engine.
// This run needs no network beyond loopback. OpenCode is told not to fetch its model catalogue
// (OPENCODE_DISABLE_MODELS_FETCH=1), because without egress that fetch never returns. Claude Code is held to two
// retries (CLAUDE_CODE_MAX_RETRIES=2): with its default it retries a refused connection or a 401 for minutes, and
// a workflow killed at its time bound has not reported its failure clearly.
import * as fs from "node:fs";
import * as path from "node:path";
import { parseArgs } from "node:util";
import { startFakeUpstream } from "../tests/fixtures/fake-upstream.ts";
import { BLUEPRINT, loadManifest, releaseIndex } from "./core.ts";
import { modelVersion } from "./decide.ts";

const MODEL = "blueprint-agent-v0";
const UPSTREAM_MODEL = "fake-upstream-model";

interface Outcome {
  client: string;
  version: string;
  workflow: string;
  completed: boolean;
  detail: string;
}

interface Trace {
  path: string;
  status: number;
  body: Record<string, unknown> | null;
  blocks: string[];
  error: string | null;
}

async function freePort(): Promise<number> {
  const s = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response() });
  const p = s.port as number;
  s.stop(true);
  return p;
}

async function main() {
  const { values } = parseArgs({ args: process.argv.slice(2), options: { out: { type: "string" }, claude: { type: "string" }, opencode: { type: "string" }, work: { type: "string" } } });
  if (!values.out) throw new Error("--out FILE is required");
  const work = path.resolve(values.work ?? fs.mkdtempSync(path.join(process.env.TMPDIR ?? path.join(process.env.HOME ?? ".", "tmp"), "bp-conformance-")));
  fs.mkdirSync(work, { recursive: true });
  const claude = values.claude ?? Bun.which("claude");
  const opencode = values.opencode ?? Bun.which("opencode");
  // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: the --claude option above
  // and this both-CLIs-required check go with anthropic.ts; only opencode stays required.
  if (!claude || !opencode) throw new Error("both CLIs are required: pass --claude and --opencode");

  const token = `bp-conformance-${crypto.randomUUID()}`;
  const keyFile = path.join(work, "engine.key");
  fs.writeFileSync(keyFile, token, { mode: 0o600 });
  const trace = path.join(work, "trace.jsonl");
  const proj = path.join(work, "proj");
  fs.mkdirSync(proj, { recursive: true });
  fs.writeFileSync(path.join(proj, "notes.txt"), "The quarterly retry budget is seven attempts.\n");

  const up = startFakeUpstream();
  const port = await freePort();
  const base = `http://127.0.0.1:${port}`;
  let engineProc: ReturnType<typeof Bun.spawn> | null = null;
  const startEngine = async () => {
    // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) EDIT: add `BLUEPRINT_ENGINE_INDEX_SHA256: index.sha256`
    // to the env below once the pin is required (this file builds `releaseIndex()` later, in its main path; hoist it).
    engineProc = Bun.spawn([process.execPath, "--no-install", path.join(BLUEPRINT, "engine", "serve.ts")], {
      env: { ...process.env, BLUEPRINT_ENGINE_API_KEY_FILE: keyFile, BLUEPRINT_ENGINE_UPSTREAM_URL: up.url, BLUEPRINT_ENGINE_UPSTREAM_MODEL: UPSTREAM_MODEL, BLUEPRINT_ENGINE_PORT: String(port), BLUEPRINT_ENGINE_TRACE_FILE: trace },
      stdout: "pipe",
      stderr: "inherit",
    });
    const reader = (engineProc.stdout as ReadableStream<Uint8Array>).getReader();
    const { value } = await reader.read();
    if (!new TextDecoder().decode(value).includes("listening")) throw new Error("the engine did not start");
  };
  const stopEngine = async () => {
    engineProc?.kill("SIGKILL");
    await engineProc?.exited;
    engineProc = null;
  };
  const traces = (): Trace[] => (fs.existsSync(trace) ? fs.readFileSync(trace, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : []);

  const cc = path.join(work, "claude-config");
  const oc = path.join(work, "opencode");
  for (const d of ["config", "data", "cache", "state"]) fs.mkdirSync(path.join(oc, d), { recursive: true });
  const ocConfig = (model: string) => {
    const f = path.join(oc, `opencode-${model}.json`);
    fs.writeFileSync(
      f,
      JSON.stringify({
        $schema: "https://opencode.ai/config.json",
        provider: { blueprint: { npm: "@ai-sdk/openai-compatible", name: "Blueprint", options: { baseURL: `${base}/v1`, apiKey: "{env:BLUEPRINT_API_KEY}" }, models: { [model]: { name: model } } } },
        model: `blueprint/${model}`,
        small_model: `blueprint/${model}`,
        autoupdate: false,
        share: "disabled",
      }),
    );
    return f;
  };

  type Run = { code: number | null; out: string };
  const clients = {
    // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: this claude-code client
    // entry goes with anthropic.ts if decisions.md names no consumer for it.
    "claude-code": {
      version: Bun.spawnSync([claude, "--version"]).stdout.toString().trim(),
      spawn(prompt: string, o: { cont?: boolean; key?: string; model?: string } = {}) {
        const env: Record<string, string> = { PATH: process.env.PATH ?? "/usr/bin:/bin", HOME: process.env.HOME ?? work, CLAUDE_CONFIG_DIR: cc, ANTHROPIC_BASE_URL: base, ANTHROPIC_AUTH_TOKEN: o.key ?? token, ANTHROPIC_CUSTOM_MODEL_OPTION: MODEL, ANTHROPIC_DEFAULT_HAIKU_MODEL: MODEL, CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1", CLAUDE_CODE_MAX_RETRIES: "2" };
        return Bun.spawn([claude, "-p", prompt, "--model", o.model ?? MODEL, ...(o.cont ? ["--continue"] : [])], { cwd: proj, env, stdout: "pipe", stderr: "pipe" });
      },
    },
    opencode: {
      version: Bun.spawnSync([opencode, "--version"]).stdout.toString().trim(),
      spawn(prompt: string, o: { cont?: boolean; key?: string; model?: string } = {}) {
        const model = o.model ?? MODEL;
        const env: Record<string, string> = { PATH: "/usr/bin:/bin", HOME: oc, XDG_CONFIG_HOME: path.join(oc, "config"), XDG_DATA_HOME: path.join(oc, "data"), XDG_CACHE_HOME: path.join(oc, "cache"), XDG_STATE_HOME: path.join(oc, "state"), OPENCODE_CONFIG: ocConfig(model), BLUEPRINT_API_KEY: o.key ?? token, OPENCODE_DISABLE_AUTOUPDATE: "1", OPENCODE_DISABLE_MODELS_FETCH: "1", OPENCODE_DISABLE_DEFAULT_PLUGINS: "1", OPENCODE_DISABLE_LSP_DOWNLOAD: "1" };
        return Bun.spawn([opencode, "run", prompt, "-m", `blueprint/${model}`, ...(o.cont ? ["--continue"] : [])], { cwd: proj, env, stdout: "pipe", stderr: "pipe" });
      },
    },
  };

  const finish = async (p: ReturnType<typeof Bun.spawn>, ms: number): Promise<Run> => {
    const timer = setTimeout(() => p.kill("SIGKILL"), ms);
    const [out, err] = await Promise.all([new Response(p.stdout as ReadableStream).text(), new Response(p.stderr as ReadableStream).text()]);
    const code = await p.exited;
    clearTimeout(timer);
    return { code, out: `${out}\n${err}` };
  };
  // A clear failure: the client exits by itself, non-zero, and says why. Killed at the time bound is not clear.
  const failed = (r: Run, needle: RegExp) => r.code !== 0 && r.code !== null && r.code < 128 && needle.test(r.out);

  const outcomes: Outcome[] = [];
  await startEngine();
  try {
    for (const [name, c] of Object.entries(clients)) {
      const record = (workflow: string, completed: boolean, detail: string) => outcomes.push({ client: name, version: c.version, workflow, completed, detail });
      // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: the claude-code client is the
      // one /v1/messages consumer here; name it in decisions.md to keep the adapter, or drop this Messages path with anthropic.ts.
      const path_ = name === "claude-code" ? "/v1/messages" : "/v1/chat/completions";
      const mine = () => traces().filter((t) => t.path.startsWith(path_));

      // startup, text, streaming
      let n = mine().length;
      const hello = await finish(c.spawn("Hello, which Blueprint rule covers retries?"), 120_000);
      let seen = mine().slice(n);
      const ok = seen.filter((t) => t.status === 200);
      record("startup", hello.code === 0 && ok.some((t) => t.body?.model === MODEL), `exit ${hello.code}; ${seen.length} request(s) to ${path_}, refusals the client recovered from: ${seen.filter((t) => t.status === 400).map((t) => (t.error ?? "").slice(0, 120)).join(" | ") || "none"}`);
      record("text", hello.code === 0 && /Blueprint engine answer\. \[[^\]]+\]/.test(hello.out), hello.out.match(/Blueprint engine answer\.[^\n]*/)?.[0] ?? `exit ${hello.code}, no grounded answer`);
      record("streaming", ok.length > 0 && ok.every((t) => t.body?.stream === true), `${ok.length} streamed answer(s) parsed`);

      // multi-turn
      n = mine().length;
      const again = await finish(c.spawn("And what does it say about backoff?", { cont: true }), 120_000);
      seen = mine().slice(n).filter((t) => t.status === 200);
      const multi = seen.some((t) => t.blocks.some((b) => b.startsWith("assistant:")) && Number(String(t.body?.messages).match(/\d+/)?.[0] ?? 0) >= 3);
      record("multi_turn", again.code === 0 && multi, `exit ${again.code}; continued request carries the earlier assistant turn: ${multi}`);

      // tool round trip
      n = mine().length;
      const tool = await finish(c.spawn("Please read the file notes.txt and tell me the budget."), 120_000);
      seen = mine().slice(n);
      const resultSent = seen.some((t) => t.status === 200 && t.blocks.some((b) => b === "user:tool_result" || b.startsWith("tool:")));
      record("tool_round_trip", tool.code === 0 && resultSent && /seven attempts/.test(tool.out), `exit ${tool.code}; tool result sent back: ${resultSent}`);

      // cancellation: interrupt the client while the upstream holds the answer
      const abortedBefore = up.aborted;
      const p = c.spawn("hold-for-cancel please");
      const t0 = Date.now();
      while (!up.requests.some((r) => JSON.stringify(r.body).includes("hold-for-cancel please")) && Date.now() - t0 < 60_000) await Bun.sleep(100);
      await Bun.sleep(300);
      p.kill("SIGINT");
      const cancelled = await finish(p, 30_000);
      const t1 = Date.now();
      while (up.aborted === abortedBefore && Date.now() - t1 < 15_000) await Bun.sleep(100);
      up.requests.splice(0, up.requests.length);
      record("cancellation", up.aborted > abortedBefore, `client exit ${cancelled.code}; upstream call aborted: ${up.aborted > abortedBefore}`);

      // errors: a wrong key and an unknown model, each reported by the client
      const badKey = await finish(c.spawn("hello", { key: "wrong-key" }), 120_000);
      const badModel = await finish(c.spawn("hello", { model: "no-such-model" }), 120_000);
      const statuses = traces().map((t) => t.status);
      record(
        "errors",
        failed(badKey, /401|authenticat|api key/i) && failed(badModel, /404|not served|not found|may not exist/i) && statuses.includes(401) && statuses.includes(404),
        `wrong key: exit ${badKey.code}; unknown model: exit ${badModel.code}`,
      );

      // recovery: the engine down, then restarted
      await stopEngine();
      const down = await finish(c.spawn("hello while down"), 90_000);
      await startEngine();
      const back = await finish(c.spawn("hello after restart"), 120_000);
      record("recovery", failed(down, /ECONNREFUSED|refused|unable to connect|connect/i) && back.code === 0 && /Blueprint engine answer/.test(back.out), `while down: exit ${down.code}; after restart: exit ${back.code}`);
    }
  } finally {
    await stopEngine();
    up.stop();
  }

  const manifest = loadManifest(path.join(BLUEPRINT, "engine", "engine.json"));
  const index = releaseIndex();
  const commit = Bun.spawnSync(["git", "rev-parse", "HEAD"], { cwd: BLUEPRINT }).stdout.toString().trim();
  const dirty = Bun.spawnSync(["git", "status", "--porcelain", "--", "engine"], { cwd: BLUEPRINT }).stdout.toString().trim() !== "";
  const evidence = {
    format: "agent-evidence/1",
    recorded_at: new Date().toISOString(),
    commit: dirty ? `${commit}+uncommitted-engine-changes` : commit,
    engine: { engine: manifest.engine, model: MODEL, index_sha256: index.sha256, upstream_model: UPSTREAM_MODEL, model_version: modelVersion(manifest.engine, UPSTREAM_MODEL, index.sha256), upstream: "tests/fixtures/fake-upstream.ts: scripted, not a language model" },
    clients: Object.fromEntries(Object.entries(clients).map(([k, v]) => [k, v.version])),
    client_workflows: outcomes,
  };
  fs.writeFileSync(values.out, `${JSON.stringify(evidence, null, 2)}\n`);
  for (const o of outcomes) console.log(`${o.completed ? "PASS" : "FAIL"} ${o.client.padEnd(12)} ${o.workflow.padEnd(16)} ${o.detail}`);
  return outcomes.every((o) => o.completed) ? 0 : 1;
}

if (import.meta.main) process.exit(await main());
