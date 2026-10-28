// The reviewed pilot set (tests/fixtures/reviewed-pilot.json, format in docs/dataset-format.md) against Blueprint's
// own pilot scenarios. Platform enforces the same rules when it admits the set ("Reviewed audit datasets" in
// platform/docs/architecture.md); this test keeps the labels themselves consistent with the scenarios they cite.
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { FIXTURES, REPO } from "./helpers.ts";

interface Scenario {
  scenario_id: string;
  family_id: string;
  source: string;
  class: string;
  split: string;
  applicable_rule_ids: string[];
  inapplicable_rule_ids: string[];
  label: { outcome: string; rationale: string; missing_facts: string[] };
  labeler: string;
  reviewer: string;
  review_status: string;
}

const pilot = JSON.parse(fs.readFileSync(path.join(FIXTURES, "reviewed-pilot.json"), "utf8")) as {
  format: string;
  version: string;
  scenarios: Scenario[];
};

/** Every rule ID the evaluator's output for a scenario names: checks, unevaluated catalog rules, finding refs. */
function ruleIds(source: string): Set<string> {
  const out = JSON.parse(fs.readFileSync(path.join(FIXTURES, "pilot-python", `${source}.json`), "utf8"));
  return new Set<string>([
    ...out.checks.map((c: { id: string }) => c.id),
    ...out.not_evaluated.map((r: { rule: string }) => r.rule),
    ...out.findings.map((f: { rule_ref: string }) => f.rule_ref),
  ]);
}

/** The first key seen in two different splits, or null. */
function leak(key: (s: Scenario) => string): string | null {
  const seen = new Map<string, string>();
  for (const s of pilot.scenarios) {
    const k = key(s);
    const prev = seen.get(k);
    if (prev !== undefined && prev !== s.split) return k;
    seen.set(k, s.split);
  }
  return null;
}

describe("reviewed pilot set", () => {
  test("names its format and only scenarios Blueprint holds", () => {
    expect(pilot.format).toBe("reviewed-pilot/1");
    for (const s of pilot.scenarios) {
      expect(fs.existsSync(path.join(REPO, "tests", "scenarios", s.source, "snapshot"))).toBe(true);
    }
  });

  test("every cited rule resolves in its source scenario's evaluator output", () => {
    for (const s of pilot.scenarios) {
      const known = ruleIds(s.source);
      for (const r of [...s.applicable_rule_ids, ...s.inapplicable_rule_ids]) {
        expect(`${s.scenario_id}: ${r} ${known.has(r) ? "resolves" : "is unknown"}`).toEndWith("resolves");
      }
    }
  });

  test("a family and a source scenario each sit in one split", () => {
    expect(leak((s) => s.family_id)).toBeNull();
    expect(leak((s) => s.source)).toBeNull();
  });

  test("covers every class, and each class agrees with its label", () => {
    const classes = new Set(pilot.scenarios.map((s) => s.class));
    expect([...classes].sort()).toEqual(["conflicting", "deprecated", "insufficient_context", "negative", "positive"]);
    for (const s of pilot.scenarios) {
      const n = s.applicable_rule_ids.length;
      const insufficient = s.label.outcome === "insufficient_context";
      const ok =
        { positive: n > 0, negative: n === 0 && s.inapplicable_rule_ids.length > 0, conflicting: n >= 2, deprecated: n > 0 }[
          s.class
        ] ?? (insufficient && s.label.missing_facts.length > 0);
      expect(`${s.scenario_id}: ${ok && (s.class === "insufficient_context") === insufficient}`).toEndWith("true");
    }
  });

  test("every scenario is reviewed, and held-out reviews are independent", () => {
    expect(pilot.scenarios.some((s) => s.split === "held_out")).toBe(true);
    for (const s of pilot.scenarios) {
      expect(s.review_status).toBe("approved");
      expect(s.label.rationale.trim().length).toBeGreaterThan(0);
      if (s.split === "held_out") expect(s.reviewer).not.toBe(s.labeler);
    }
  });
});
