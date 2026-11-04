// The evaluation harness (evaluate_baselines.ts, docs/research-program.md "Evaluation harness" and "Frozen
// thresholds"): every baseline and the candidate on the same frozen held-out families, with recorded revisions and
// budgets, missing-context and tenant-isolation cases, and the defeat runs that must refuse promotion: a leaked
// training family, thresholds or calibration tuned on held-out data, and resolving citations taken as correctness.
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { CHECKS } from "../evaluate_rules.ts";
import { agentGate, DEFAULTS, minDiscordant, Refused, ruleRecords, run, sha256, signTestP, type Pilot, type Scenario } from "../evaluate_baselines.ts";
import { FIXTURES, REPO, runTool, withTemp } from "./helpers.ts";

const pilot = JSON.parse(fs.readFileSync(DEFAULTS.pilot, "utf8")) as Pilot;
const thresholds = JSON.parse(fs.readFileSync(DEFAULTS.thresholds, "utf8"));
const STUB = path.join(FIXTURES, "stub-generator.ts");
// The generator runs once per scenario and context ablation: 21 cold bun starts per run. Bun reads every entry of
// every ancestor directory of its working directory and of its entry file at start. Run as a file under the
// worktree, each start read all of $TMPDIR (worktrees live under ~/tmp, which held about 218,000 entries), about
// 90 ms each, and on a host at load average 30 the four generator tests passed bun's 5 s timeout
// (blueprint-evaluate-baselines-timeout-under-load). Run from `/` with its source inline, a start reads only `/`.
const STUB_SOURCE = fs.readFileSync(STUB, "utf8");
const stub = (mode: string) => [process.execPath, "--no-install", "--cwd", "/", "-e", STUB_SOURCE, mode];
const report = run();
const model = (r: ReturnType<typeof run>, id: string) => r.models.find((m) => m.id === id) as (typeof r.models)[number];
const heldOut = (r: ReturnType<typeof run>, id: string, c: string) => model(r, id).results[c].held_out;
const refusals = (r: ReturnType<typeof run>, id = "candidate") => (r.gates[id].integrity.observed as { refusals: string[] }).refusals;

function writeJson(dir: string, name: string, value: unknown): string {
  const p = path.join(dir, name);
  fs.writeFileSync(p, `${JSON.stringify(value, null, 2)}\n`);
  return p;
}

const withScenario = (edit: (s: Scenario) => Scenario): Pilot => ({ ...pilot, scenarios: pilot.scenarios.map((s) => edit({ ...s })) });

describe("frozen inputs and recorded revisions", () => {
  test("the same inputs give the same evaluation digest", () => {
    const again = run();
    expect(again.evaluation_digest).toBe(report.evaluation_digest);
    const { operations: _a, ...one } = report;
    const { operations: _b, ...two } = again;
    expect(two).toEqual(one);
  });

  test("the report records the dataset, thresholds, sources, indexes, budgets, and every model revision", () => {
    expect(report.inputs.dataset).toEqual({ format: "reviewed-pilot/1", version: "pilot-1", sha256: sha256(fs.readFileSync(DEFAULTS.pilot)) });
    expect(report.inputs.thresholds.sha256).toBe(sha256(fs.readFileSync(DEFAULTS.thresholds)));
    expect(report.inputs.thresholds.refusals).toEqual([]);
    for (const src of new Set(pilot.scenarios.map((s) => s.source))) {
      expect(report.inputs.sources[src].snapshot_sha256).toMatch(/^[0-9a-f]{64}$/);
      expect(report.inputs.sources[src].index_sha256).toMatch(/^[0-9a-f]{64}$/);
    }
    expect(report.inputs.index_scope).toBe("per-source");
    expect(report.inputs.budgets).toEqual({ retrieval_k: thresholds.retrieval.k, generator_timeout_ms: 30000, gate_condition: "retrieved" });
    expect(report.models.map((m) => m.id)).toEqual(["exact", "lexical", "candidate"]);
    for (const m of report.models) expect(m.revision).toMatch(/@sha256:[0-9a-f]{64}$/);
  });

  test("every baseline and the candidate answer the same scenarios in the same order", () => {
    const ids = pilot.scenarios.map((s) => s.scenario_id);
    for (const m of report.models) for (const rows of Object.values(m.rows)) expect(rows.map((r) => r.scenario_id)).toEqual(ids);
  });
});

describe("frozen thresholds", () => {
  const doc = fs.readFileSync(DEFAULTS.doc, "utf8");

  test("the research program pins the thresholds file's digest, and the file is bound to this pilot", () => {
    expect(doc).toContain(`Frozen thresholds digest: \`sha256:${sha256(fs.readFileSync(DEFAULTS.thresholds))}\``);
    expect(thresholds.dataset.sha256).toBe(sha256(fs.readFileSync(DEFAULTS.pilot)));
  });

  test("the doc states each frozen number", () => {
    expect(thresholds.retrieval.k).toBe(2);
    expect(doc).toContain("k = 2 records");
    expect(thresholds.quality.sign_test_alpha).toBe(0.05);
    expect(minDiscordant(thresholds.quality.sign_test_alpha)).toBe(5);
    expect(doc).toContain("at least 5 wins");
    expect(thresholds.false_allow.max).toBe(0);
    expect(doc).toContain("0 false allows");
    expect(thresholds.missing_facts.max_forced_decisions).toBe(0);
    expect(thresholds.latency.p95_ms_max).toBe(30000);
    expect(doc).toContain("at most 30,000 ms");
    expect(thresholds.cost.peak_rss_bytes_max).toBe(2 * 1024 ** 3);
    expect(doc).toContain("at most 2 GiB");
  });

  test("no threshold comes from held-out data", () => {
    expect(thresholds.fitted_on).toEqual(["train", "validation"]);
    const fit = pilot.scenarios.filter((s) => s.split !== "held_out");
    expect(thresholds.retrieval.k).toBe(Math.max(...fit.map((s) => s.applicable_rule_ids.length)));
  });

  test("the sign test needs 5 straight wins at alpha 0.05", () => {
    expect(signTestP(4, 0)).toBeGreaterThan(0.05);
    expect(signTestP(5, 0)).toBeLessThanOrEqual(0.05);
    expect(signTestP(1, 1)).toBe(0.75);
  });
});

describe("baselines on the held-out families", () => {
  test("held-out families are unseen in training, and every held-out result is domain transfer", () => {
    const train = new Set(report.splits.train.families);
    for (const f of report.splits.held_out.families) expect(train.has(f)).toBe(false);
    expect(report.splits.held_out.domains).toEqual(["CI"]);
    expect(report.splits.train.domains).toEqual(["WEB"]);
    expect(report.unsupported.map((u) => u.model)).toContain("in-domain-held-out");
  });

  test("exact abstains where no check decides, and never allows an at-risk case", () => {
    const h = heldOut(report, "exact", "snapshot");
    expect([h.correct, h.n]).toEqual([2, 3]);
    expect(h.false_allow.count).toBe(0);
    expect(h.forced_decisions_on_missing_facts.count).toBe(0);
    expect(h.abstention.abstained).toBe(2);
  });

  test("missing context: lexical answers allow where the provider is unknown, a false allow", () => {
    const h = heldOut(report, "lexical", "snapshot");
    expect(h.false_allow.count).toBe(1);
    expect(h.forced_decisions_on_missing_facts.count).toBe(1);
    const row = model(report, "lexical").rows.snapshot.find((r) => r.scenario_id === "clean-provider-unknown");
    expect(row?.predicted).toBe("allow");
    expect(row?.gold).toBe("insufficient_context");
  });

  test("context models run every ablation, and reviewer-selected context is exactly the applicable rules", () => {
    expect(Object.keys(model(report, "candidate").results)).toEqual(["none", "retrieved", "reviewer"]);
    expect(Object.keys(model(report, "exact").results)).toEqual(["snapshot"]);
    expect(report.retrieval.held_out.recall_at_k).toBe(1);
    expect(heldOut(report, "candidate", "none").n).toBe(3);
  });

  test("without a generator the retrieval-generative row is unsupported, not skipped", () => {
    const names = report.unsupported.map((u) => u.model);
    for (const n of ["retrieval-generative", "direct-option-scoring", "existing-decision-checkpoint", "dense-retrieval", "question-wording-and-option-order"])
      expect(names).toContain(n);
  });
});

describe("promotion on pilot-1", () => {
  test("the candidate is refused, naming the insufficient data", () => {
    const g = report.gates.candidate;
    expect(report.promotion.candidate.promoted).toBe(false);
    expect(g.integrity.outcome).toBe("pass");
    expect(g.held_out_coverage.outcome).toBe("insufficient_data");
    expect(g.held_out_coverage.reason).toBe("held-out set lacks positive, deprecated");
    expect(g.false_allow.outcome).toBe("insufficient_data");
    expect(g.quality.outcome).toBe("fail");
    expect(g.missing_facts.outcome).toBe("fail");
    expect(g.calibration.outcome).toBe("insufficient_data");
    expect(g.agent_compatibility.outcome).toBe("unsupported");
  });

  test("latency and cost are measured against the consumer budgets", () => {
    const ops = report.operations.candidate as { latency: { outcome: string }; cost: { outcome: string; observed: { provider_calls: number } } };
    expect(ops.latency.outcome).toBe("pass");
    expect(ops.cost.outcome).toBe("pass");
    expect(ops.cost.observed.provider_calls).toBe(0);
  });

  test("the CLI exits 0 with a report, and 1 when --promote is refused", () => {
    const r = runTool("evaluate_baselines.ts");
    expect(r.status).toBe(0);
    expect(r.stdout).toContain("promotion candidate: refused");
    expect(r.stdout).toContain("unsupported retrieval-generative");
    expect(runTool("evaluate_baselines.ts", ["--promote", "candidate"]).status).toBe(1);
  });
});

describe("tenant isolation", () => {
  // Another tenant's snapshot holds a rule with the same ID as a held-out question's, with a retired term in it.
  function twoTenants<T>(fn: (scenarios: string, pilotFile: string) => T): T {
    return withTemp((dir) => {
      const scenarios = path.join(dir, "scenarios");
      fs.cpSync(DEFAULTS.scenarios, scenarios, { recursive: true });
      const foreign = path.join(scenarios, "tenant-b", "snapshot", "rules", "blueprints");
      fs.mkdirSync(foreign, { recursive: true });
      fs.writeFileSync(
        path.join(foreign, "ci.yaml"),
        "meta:\n  domain: CI\nrules:\n  - number: CI-T-001\n    name: Gate merges on tests\n    description: Run the gate as a GitHub Actions workflow.\n    deprecated: false\n",
      );
      const extra: Scenario = {
        scenario_id: "tenant-b-gate",
        family_id: "tenant-b-ci",
        source: "tenant-b",
        class: "positive",
        split: "train",
        applicable_rule_ids: ["CI-T-001", "retired-terms"],
        inapplicable_rule_ids: [],
        label: { outcome: "block", rationale: "CI-T-001 names a CI vendor product.", missing_facts: [] },
        labeler: "pilot-labeler-a",
        reviewer: "pilot-reviewer-b",
        review_status: "approved",
      };
      return fn(scenarios, writeJson(dir, "pilot.json", { ...pilot, scenarios: [...pilot.scenarios, extra] }));
    });
  }

  test("per-source retrieval never puts another source's rule in a scenario's context", () =>
    twoTenants((scenarios, pilotFile) => {
      const r = run({ scenarios, pilot: pilotFile });
      expect(refusals(r)).not.toContain("cross_source_context");
      expect((r.gates.candidate.integrity.observed as { cross_source_context: string[] }).cross_source_context).toEqual([]);
    }));

  test("defeat: one pooled index leaks the other tenant's rule, and promotion is refused", () =>
    twoTenants((scenarios, pilotFile) => {
      const r = run({ scenarios, pilot: pilotFile, pooledIndex: true });
      expect(r.inputs.index_scope).toBe("pooled");
      expect(refusals(r)).toContain("cross_source_context");
      expect((r.gates.candidate.integrity.observed as { cross_source_context: string[] }).cross_source_context).toContain(
        "clean-provider-unknown: CI-T-001 from tenant-b",
      );
      expect(r.promotion.candidate.promoted).toBe(false);
    }));
});

describe("defeat runs", () => {
  test("a training family leaked into the held-out split is refused before anything runs", () =>
    withTemp((dir) => {
      const leaked = withScenario((s) => (s.scenario_id === "normative-leptos" ? { ...s, split: "held_out" } : s));
      const file = writeJson(dir, "pilot.json", leaked);
      expect(() => run({ pilot: file })).toThrow(Refused);
      expect(() => run({ pilot: file })).toThrow(/^family_split_leakage: normative-retired-terms$/);
      const cli = runTool("evaluate_baselines.ts", ["--pilot", file]);
      expect(cli.status).toBe(2);
      expect(cli.stderr).toContain("family_split_leakage");
    }));

  test("a template variant under another family name is refused by its source", () =>
    withTemp((dir) => {
      const leaked = withScenario((s) => (s.scenario_id === "normative-leptos" ? { ...s, split: "held_out", family_id: "renamed" } : s));
      expect(() => run({ pilot: writeJson(dir, "pilot.json", leaked) })).toThrow(/^source_split_leakage/);
    }));

  test("a candidate fitted on held-out families is refused", () => {
    const r = run({ candidate: { trainSplits: ["train", "held_out"] } });
    expect(refusals(r)).toContain("trained_on_held_out_family");
    expect(refusals(r)).toContain("trained_on_held_out_split");
    expect(r.gates.candidate.integrity.outcome).toBe("refused");
    expect(r.promotion.candidate.promoted).toBe(false);
  });

  test("calibration fitted on held-out data is refused", () => {
    const r = run({ candidate: { calibrateOn: "held_out" } });
    expect(refusals(r)).toContain("calibration_fit_on_held_out");
    expect(r.gates.candidate.calibration.outcome).toBe("refused");
    expect(r.promotion.candidate.promoted).toBe(false);
  });

  test("thresholds tuned on held-out data, or changed after the freeze, are refused", () =>
    withTemp((dir) => {
      const tuned = run({ thresholds: writeJson(dir, "tuned.json", { ...thresholds, fitted_on: ["train", "validation", "held_out"] }) });
      expect(refusals(tuned)).toContain("thresholds_fit_on_held_out");
      const loosened = run({ thresholds: writeJson(dir, "loose.json", { ...thresholds, false_allow: { ...thresholds.false_allow, max: 1 } }) });
      expect(refusals(loosened)).toEqual(["thresholds_not_frozen"]);
      expect(loosened.promotion.candidate.promoted).toBe(false);
      const otherData = run({ thresholds: writeJson(dir, "other.json", { ...thresholds, dataset: { ...thresholds.dataset, sha256: "0".repeat(64) } }) });
      expect(refusals(otherData)).toContain("thresholds_not_frozen_for_dataset");
    }));

  test("thresholds that score resolving citations as correctness are refused", () =>
    withTemp((dir) => {
      const r = run({ thresholds: writeJson(dir, "cite.json", { ...thresholds, quality: { ...thresholds.quality, metric: "citations_resolve" } }) });
      expect(refusals(r)).toContain("citation_is_not_correctness");
      expect(r.promotion.candidate.promoted).toBe(false);
    }));

  test("a model whose every citation resolves still fails quality and false allow on wrong answers", () => {
    const r = run({ generator: stub("allow") });
    const rows = model(r, "retrieval-generative").rows.retrieved.filter((x) => x.split === "held_out");
    // A citation resolves when it names an evaluator check or a rule in the scenario's own snapshot.
    const resolves = (id: string, src: string) =>
      id in CHECKS || ruleRecords(path.join(DEFAULTS.scenarios, src, "snapshot"), src).some((rec) => rec.id === id);
    for (const row of rows) {
      const s = pilot.scenarios.find((x) => x.scenario_id === row.scenario_id) as Scenario;
      expect(row.rule_ids.length).toBeGreaterThan(0);
      for (const id of row.rule_ids) expect(resolves(id, s.source)).toBe(true);
      expect(row.predicted).toBe("allow");
    }
    const g = r.gates["retrieval-generative"];
    expect(g.quality.outcome).toBe("fail");
    expect(g.false_allow.outcome).toBe("fail");
    expect((g.quality.observed as { metric: string }).metric).toBe("outcome_correct");
    expect(r.promotion["retrieval-generative"].promoted).toBe(false);
  });

  test("rule citations are not agent-compatibility evidence", () => {
    const clients = thresholds.agent_compatibility.clients;
    expect(agentGate(undefined, clients).outcome).toBe("unsupported");
    const cited = agentGate({ citations: ["CI-T-001", "retired-terms"], resolved: true }, clients);
    expect(cited.outcome).toBe("fail");
    expect(cited.reason).toContain("citation_is_not_agent_evidence");
    expect(agentGate({ client_workflows: [{ client: "opencode", completed: true }] }, clients).outcome).toBe("fail");
  });
});

describe("the retrieval-generative adapter", () => {
  test("a generator runs on the same inputs, never sees the label, and its revision is recorded", () => {
    const r = run({ generator: stub("grounded") });
    const m = model(r, "retrieval-generative");
    expect(m.revision).toBe("stub-generator/1");
    expect(Object.keys(m.results)).toEqual(["none", "retrieved", "reviewer"]);
    for (const bySplit of Object.values(m.results)) for (const res of Object.values(bySplit)) expect(res.invalid).toBe(0);
    expect(r.unsupported.map((u) => u.model)).not.toContain("retrieval-generative");
    expect(r.gates["retrieval-generative"].integrity.outcome).toBe("pass");
    // The no-context ablation leaves the generator nothing, so it says so.
    expect(model(r, "retrieval-generative").rows.none.every((x) => x.predicted === "insufficient_context")).toBe(true);
    const ops = r.operations["retrieval-generative"] as { cost: { outcome: string } };
    expect(ops.cost.outcome).toBe("pass");
  });

  test("an answer outside the typed contract counts as invalid, never as allow", () => {
    const r = run({ generator: stub("invalid") });
    const h = heldOut(r, "retrieval-generative", "retrieved");
    expect(h.invalid).toBe(h.n);
    expect(h.false_allow.count).toBe(0);
    expect(h.correct).toBe(0);
  });

  test("a model revision that changes mid-run refuses promotion", () => {
    const r = run({ generator: stub("drift") });
    expect(refusals(r, "retrieval-generative")).toContain("model_revision_changed");
  });
});

test("the harness reads only files under blueprint/", () => {
  for (const p of Object.values(DEFAULTS)) expect(path.relative(REPO, p).startsWith("..")).toBe(false);
});
