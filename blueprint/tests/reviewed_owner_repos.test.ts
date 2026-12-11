// The reviewed set owner-repos-1 (tests/fixtures/reviewed-owner-repos.json) against its sources: Blueprint's rules
// tree at six commits of the owner's own repositories (tests/fixtures/owner-repos-sources.json), read from this
// monorepo's history. Platform admits the same set over the owner's hosted audits
// (platform/tests/hosted_owner_repos_dataset.rs); this test keeps the labels consistent with the trees they cite.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { CLASSES, type Pilot, validatePilot } from "../evaluate_baselines.ts";
import { evaluate } from "../evaluate_rules.ts";
import { loadSources, materialize } from "../evaluation/owner_repo_snapshots.ts";
import { FIXTURES, REPO, tempDir } from "./helpers.ts";

const set = JSON.parse(fs.readFileSync(path.join(FIXTURES, "reviewed-owner-repos.json"), "utf8")) as Pilot;
const sources = loadSources();
let dir = "";

beforeAll(() => {
  dir = tempDir();
  materialize(path.resolve(REPO, ".."), dir, sources);
});

afterAll(() => {
  if (dir) fs.rmSync(dir, { recursive: true, force: true });
});

describe("reviewed set owner-repos-1", () => {
  test("passes the harness's own admission rules and names only listed sources", () => {
    expect(set.format).toBe("reviewed-pilot/1");
    expect(set.version).toBe("owner-repos-1");
    for (const s of set.scenarios) {
      expect(Object.keys(sources)).toContain(s.source);
      expect(sources[s.source].split).toBe(s.split);
    }
    expect(() => validatePilot(set, dir)).not.toThrow();
  });

  test("every labeler and reviewer is an AI agent, and no scenario is reviewed by its labeler", () => {
    for (const s of set.scenarios) {
      expect(s.labeler.startsWith("ai-agent:")).toBe(true);
      expect(s.reviewer.startsWith("ai-agent:")).toBe(true);
      expect(s.reviewer).not.toBe(s.labeler);
      expect(s.review_status).toBe("approved");
    }
  });

  test("the held-out split holds every class and at least the 5 scenarios a sign test needs", () => {
    const held = set.scenarios.filter((s) => s.split === "held_out");
    expect(held.length).toBeGreaterThanOrEqual(5);
    for (const c of CLASSES) expect(held.some((s) => s.class === c)).toBe(true);
  });

  test("every cited rule resolves in its source, and the labels agree with the exact evaluator", () => {
    const results = new Map(Object.keys(sources).map((src) => [src, evaluate(path.join(dir, src, "snapshot"))]));
    for (const s of set.scenarios) {
      const r = results.get(s.source)!;
      const known = new Set<string>([...r.checks.map((c) => c.id), ...r.not_evaluated.map((n) => n.rule)]);
      const found = new Set(r.findings.map((f) => f.subject.split(".")[0]));
      const named = [...s.applicable_rule_ids, ...s.inapplicable_rule_ids];
      for (const id of named) expect(known.has(id)).toBe(true);
      const rules = named.filter((id) => id !== "retired-terms");
      if (s.class === "positive") for (const id of rules) expect(found.has(id)).toBe(true);
      if (s.class === "negative" || s.class === "deprecated") for (const id of rules) expect(found.has(id)).toBe(false);
    }
  });
});
