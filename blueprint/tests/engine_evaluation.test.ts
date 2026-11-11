// The engine measured against the frozen baselines: engine/decide.ts as the harness's retrieval-generative
// generator, and the coding-agent gate's completion threshold over client evidence (engine/client_conformance.ts).
// The upstream is the scripted fake, run as its own process because the harness calls its generator synchronously.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import * as path from "node:path";
import { modelVersion } from "../engine/decide.ts";
import { releaseIndex } from "../engine/core.ts";
import { keepLoopbackDirect } from "../engine/upstream.ts";
import { AGENT_WORKFLOWS, agentGate, run } from "../evaluate_baselines.ts";
import { REPO, toolEnv } from "./helpers.ts";

// The harness runs engine/decide.ts as a child; it reaches the loopback fake upstream directly even when the lane
// sets a proxy (engine/upstream.ts). This process keeps loopback direct too.
keepLoopbackDirect();

// SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) REMOVE: decision pending: if the Anthropic adapter
// is dropped, claude-code is no longer a served client; remove it here and from the agentGate evidence tests below
// (the `claude-code/tool_round_trip` drop), or keep it with a named consumer in decisions.md.
const CLIENTS = ["opencode", "claude-code"];
const index = releaseIndex();
const version = modelVersion("blueprint-agent-v0", "fake-upstream-model", index.sha256);

const evidence = (ranOn: string, drop: string | null = null) => ({
  format: "agent-evidence/1",
  engine: { model_version: ranOn },
  client_workflows: CLIENTS.flatMap((client) => AGENT_WORKFLOWS.map((workflow) => ({ client, workflow, completed: `${client}/${workflow}` !== drop }))),
});

describe("the coding-agent gate's completion threshold", () => {
  test("every workflow through every client, on the model judged, passes", () => {
    expect(agentGate(evidence(version), CLIENTS, version).outcome).toBe("pass");
  });

  test("one workflow missing fails, naming the client and workflow", () => {
    const g = agentGate(evidence(version, "claude-code/tool_round_trip"), CLIENTS, version);
    expect(g.outcome).toBe("fail");
    expect(g.reason).toContain("claude-code/tool_round_trip");
  });

  test("evidence from another model proves protocol compatibility only", () => {
    const g = agentGate(evidence("blueprint-agent-v0+some-other-model@000000000000"), CLIENTS, version);
    expect(g.outcome).toBe("unsupported");
    expect(g.reason).toContain("protocol compatibility only");
    expect(agentGate(evidence(version), CLIENTS, null).outcome).toBe("unsupported");
  });
});

describe("the engine as the retrieval-generative baseline", () => {
  let up: ReturnType<typeof Bun.spawn>;
  let url = "";

  beforeAll(async () => {
    up = Bun.spawn([process.execPath, "--no-install", path.join(REPO, "tests", "fixtures", "fake-upstream.ts"), "0"], { env: toolEnv(), stdout: "pipe" });
    const { value } = await (up.stdout as ReadableStream<Uint8Array>).getReader().read();
    url = new TextDecoder().decode(value).match(/http:\/\/\S+/)?.[0] as string;
  });
  afterAll(async () => {
    up.kill();
    await up.exited;
  });

  // The harness spawns its generator with its own environment, so the configuration rides on the command.
  const generator = () => [
    "/usr/bin/env",
    `BLUEPRINT_ENGINE_UPSTREAM_URL=${url}`,
    "BLUEPRINT_ENGINE_UPSTREAM_MODEL=fake-upstream-model",
    `NODE_PATH=${toolEnv().NODE_PATH}`,
    process.execPath,
    "--no-install",
    path.join(REPO, "engine", "decide.ts"),
  ];

  test("it runs on the frozen pilot, records the engine's model version, and is refused promotion", () => {
    const r = run({ generator: generator(), agentEvidence: evidence(version) });
    const m = r.models.find((x) => x.id === "retrieval-generative") as { revision: string };
    expect(m.revision).toBe(version);
    // The frozen thresholds and pilot are the ones the dependency froze; nothing here re-fits them.
    expect(r.inputs.thresholds.refusals).toEqual([]);
    expect(r.unsupported.some((u) => u.model === "retrieval-generative")).toBe(false);
    const g = r.gates["retrieval-generative"];
    // Tenant isolation holds: each scenario's context is its own source's rules.
    expect(g.integrity.outcome).toBe("pass");
    // The scripted upstream never allows and never forces a decision on missing facts.
    expect(g.false_allow.outcome).not.toBe("fail");
    expect(g.missing_facts.outcome).not.toBe("fail");
    // Each answer is an upstream call, which the frozen cost gate cannot price.
    const ops = r.operations["retrieval-generative"] as { cost: { outcome: string; observed: { provider_calls: number } } };
    expect(ops.cost.outcome).toBe("unsupported");
    expect(ops.cost.observed.provider_calls).toBeGreaterThan(0);
    // Client evidence on this model passes the agent gate, and only for this model.
    expect(g.agent_compatibility.outcome).toBe("pass");
    expect(r.gates.candidate.agent_compatibility.outcome).toBe("unsupported");
    // It still is not promoted: the pilot is too small for quality, and paid calls cannot be judged.
    const p = r.promotion["retrieval-generative"];
    expect(p.promoted).toBe(false);
    expect(p.blocking).toContain("cost: unsupported");
  }, 120_000);

  test("defeat: evidence with a dropped tool workflow fails the agent gate", () => {
    const r = run({ generator: generator(), agentEvidence: evidence(version, "opencode/tool_round_trip") });
    const g = r.gates["retrieval-generative"].agent_compatibility;
    expect(g.outcome).toBe("fail");
    expect(g.reason).toContain("opencode/tool_round_trip");
  }, 120_000);
});
