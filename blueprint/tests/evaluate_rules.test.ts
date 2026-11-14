// Tests for the deterministic evaluator against the pilot scenario set and the lexical baseline
// (ported from test_evaluate_rules.py).
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { CHECKS, evaluate } from "../evaluate_rules.ts";
import { baseline } from "../lexical_baseline.ts";
import { pyGet, pyList, pySorted } from "../tooling/py.ts";
import { safeLoad } from "../tooling/pyyaml.ts";
import { REPO, runTool, withTemp, writeYaml } from "./helpers.ts";

const SCENARIOS = path.join(REPO, "tests", "scenarios");
const NAMES = fs
  .readdirSync(SCENARIOS)
  .filter((n) => fs.statSync(path.join(SCENARIOS, n)).isDirectory())
  .sort();
const KEY = ["file", "line", "rule_id", "rule_ref", "subject", "evidence"] as const;

const snapshot = (name: string) => path.join(SCENARIOS, name, "snapshot");

function labelled(name: string): unknown[][] {
  const data = safeLoad(fs.readFileSync(path.join(SCENARIOS, name, "expected.yaml"), "utf8"));
  return pySorted(pyList(pyGet(data, "findings")).map((f) => KEY.map((k) => pyGet(f, k))));
}

function evaluatorKeys(name: string, termsFile?: string): unknown[][] {
  return pySorted(evaluate(snapshot(name), termsFile).findings.map((f) => KEY.map((k) => f[k])));
}

/** [file, rule number, term] of the labels, the baseline's shape. */
function labelledTriples(name: string): Set<string> {
  return new Set(labelled(name).map((f) => JSON.stringify([f[0], String(f[4]).split(".")[0], f[5]])));
}

const baselineSet = (name: string) => new Set(baseline(snapshot(name)).map((t) => JSON.stringify(t)));
const minus = (a: Set<string>, b: Set<string>) => new Set([...a].filter((x) => !b.has(x)));

describe("pilot scenarios", () => {
  test("the pilot set has scenarios", () => {
    expect(NAMES.length).toBeGreaterThanOrEqual(4);
  });

  for (const name of NAMES) {
    test(`the evaluator equals the labels: ${name}`, () => {
      expect(evaluatorKeys(name)).toEqual(labelled(name));
    });
  }

  test("the baseline is worse than the evaluator", () => {
    // The baseline flags the allowed contexts, so it disagrees with the labels where the evaluator agrees.
    const wrong = NAMES.filter((n) => {
      const b = baselineSet(n);
      const l = labelledTriples(n);
      return b.size !== l.size || [...b].some((x) => !l.has(x));
    });
    expect(wrong.length).toBeGreaterThan(0);
    for (const name of ["allowed-contexts", "out-of-scope-and-mixed"]) {
      expect(minus(baselineSet(name), labelledTriples(name)).size).toBeGreaterThan(0);
    }
  });

  test("the baseline misses nothing the labels name", () => {
    for (const name of NAMES) expect([...minus(labelledTriples(name), baselineSet(name))]).toEqual([]);
  });
});

describe("report shape", () => {
  test("findings are marked deterministic and carry the fields", () => {
    const result = evaluate(snapshot("retired-in-normative-text"));
    expect(result.findings.length).toBeGreaterThan(0);
    for (const f of result.findings) {
      expect(f.deterministic).toBe(true);
      expect(f.source).toBe("deterministic");
      for (const k of KEY) expect(f[k] === null || f[k] === undefined || f[k] === "").toBe(false);
    }
  });

  test("unchecked rules are not evaluated and never passed", () => {
    const result = evaluate(snapshot("clean"));
    expect(result.findings).toEqual([]);
    expect(new Set(result.not_evaluated.map((r) => r.rule))).toEqual(new Set(["CI-T-001", "CI-T-002"]));
    for (const r of result.not_evaluated) {
      expect(r.status).toBe("not evaluated");
      expect(JSON.stringify(r).toLowerCase()).not.toContain("pass");
    }
    expect(JSON.stringify(result).toLowerCase()).not.toContain("passed");
  });

  test("a rule a check covers leaves the not-evaluated list", () => {
    CHECKS.covering = { run: () => [], covers: ["CI-T-001"] };
    try {
      expect(new Set(evaluate(snapshot("clean")).not_evaluated.map((r) => r.rule))).toEqual(new Set(["CI-T-002"]));
    } finally {
      delete CHECKS.covering;
    }
  });

  test("the CLI prints findings and exits one", () => {
    const run = runTool("evaluate_rules.ts", [snapshot("retired-in-normative-text")]);
    expect(run.status).toBe(1);
    expect(run.stdout).toContain(
      "[deterministic] retired-terms rules/implementations/rs/web-rs.yaml:8 " +
        "retired_terms.yaml#scopes/all-rules WEB-RS-001.description names Leptos",
    );
    expect(run.stdout).toContain("not evaluated: 3 rules");
  });

  test("the CLI exits zero on a clean snapshot and two on a missing one or bad arguments", () => {
    expect(runTool("evaluate_rules.ts", [snapshot("clean")]).status).toBe(0);
    const missing = runTool("evaluate_rules.ts", ["/nonexistent-snapshot"]);
    expect(missing.status).toBe(2);
    expect(missing.stderr).toBe("evaluate_rules: /nonexistent-snapshot is not a directory\n");
    expect(runTool("evaluate_rules.ts", []).status).toBe(2);
    expect(runTool("evaluate_rules.ts", [snapshot("clean"), "--bogus"]).status).toBe(2);
    expect(runTool("evaluate_rules.ts", [snapshot("clean"), "--terms"]).status).toBe(2);
  });

  test("an empty snapshot fails as nothing evaluated", () =>
    withTemp((dir) => {
      const run = runTool("evaluate_rules.ts", [dir]);
      expect(run.status).toBe(2);
      expect(run.stderr).toContain("nothing was evaluated");
      expect(runTool("evaluate_rules.ts", ["--json", dir]).status).toBe(2);
    }));

  test("--runtime prints the bun and yaml versions and nothing else", () => {
    const run = runTool("evaluate_rules.ts", ["--runtime"]);
    expect(run.status).toBe(0);
    const yamlVersion = JSON.parse(fs.readFileSync(path.join(REPO, "package.json"), "utf8")).dependencies.yaml;
    expect(run.stdout).toBe(`{"bun": "${Bun.version}", "yaml": "${yamlVersion}"}\n`);
    expect(runTool("evaluate_rules.ts", ["--runtime", snapshot("clean")]).status).toBe(2);
  });

  test("the current catalog evaluates clean", () => {
    const result = evaluate(REPO);
    expect(result.findings).toEqual([]);
    expect(result.not_evaluated.length).toBeGreaterThan(0);
  });
});

describe("defeat run", () => {
  test("a weakened retired-terms predicate fails the labels", () => {
    // A terms file that retires nothing must make the label comparison fail.
    withTemp((tmp) => {
      const terms = path.join(tmp, "terms.yaml");
      writeYaml(terms, { scopes: [{ name: "all-rules", files: ["rules/blueprints/*.yaml"], terms: ["zzz"] }] });
      expect(evaluatorKeys("retired-in-normative-text", terms)).not.toEqual(labelled("retired-in-normative-text"));
    });
  });
});
