// Tests for the rule path consistency check (ported from test_rule_paths.py).
import { describe, expect, test } from "bun:test";
import * as path from "node:path";
import { findConflicts, pathsIn } from "../rule_paths.ts";
import { copyRules, copyTools, REPO, runTool, setRuleField, withTemp, writeYaml } from "./helpers.ts";

// ARCH-A-001 as it read before 70d23e4 (PR 77): it fixed /apps and /packages paths that
// IMPL-ARCH-RS-011 (/crates) contradicted.
const OLD_ARCH_A_001 =
  "Monorepo with collocated packages for a single product with one to three agents. " +
  "Structure includes /apps/web (browser bundle), /apps/server (API server), /packages/core " +
  "(business logic and domain types), /packages/ui (shared UI components), /packages/services " +
  "(API clients and external adapters), /packages/integrations (third-party SDK wrappers), " +
  "/tests (unit, integration, e2e), and /docs. All code shares a single version.";

function setArchA001(tmp: string) {
  setRuleField(path.join(tmp, "rules", "blueprints", "arch.yaml"), (r) => r.get("number") === "ARCH-A-001", "description", () => OLD_ARCH_A_001);
}

describe("rule paths", () => {
  test("current rules have no path conflict", () => {
    expect(findConflicts(REPO)).toEqual([]);
  });

  test("defeat run: ARCH-A-001 before PR 77 fails naming both rules", () => {
    withTemp((tmp) => {
      copyRules(tmp);
      setArchA001(tmp);
      const pairs = findConflicts(tmp).map(([a, i]) => `${a}|${i}`);
      expect(pairs).toContain("ARCH-A-001|IMPL-ARCH-RS-011");
    });
  });

  test("validate_rules fails and names both rules", () => {
    withTemp((tmp) => {
      copyRules(tmp);
      copyTools(tmp);
      setArchA001(tmp);
      const run = runTool("validate_rules.ts", [], tmp);
      expect(run.status).not.toBe(0);
      expect(run.stdout.split("\n").some((l) => l.includes("ARCH-A-001 against IMPL-ARCH-RS-011"))).toBe(true);
    });
  });

  test("matching paths pass", () => {
    withTemp((tmp) => {
      const arch = { number: "A-1", hash: "aa", type: "architecture", description: "Fixes /crates and /tests.", deprecated: false };
      const impl = {
        number: "I-1", hash: "bb", type: "implementation", description: "Uses /crates/web and /tests/e2e.", deprecated: false,
        links: [{ target: "aa", rel: "implements" }],
      };
      writeYaml(path.join(tmp, "rules", "blueprints", "a.yaml"), { rules: [arch] });
      writeYaml(path.join(tmp, "rules", "implementations", "rs", "i.yaml"), { rules: [impl] });
      expect(findConflicts(tmp)).toEqual([]);
    });
  });

  test("prose slashes are not paths", () => {
    expect(pathsIn("Use and/or https://example.com/x or a/b.")).toEqual(new Set());
    expect(pathsIn("Lives in /crates/web. Example (non-normative): /apps/web")).toEqual(new Set(["/crates/web"]));
  });

  test("deprecated and unlinked rules are ignored", () => {
    withTemp((tmp) => {
      const arch = { number: "A-1", hash: "aa", type: "architecture", description: "Fixes /apps/web.", deprecated: false };
      const impl = {
        number: "I-1", hash: "bb", type: "implementation", description: "Uses /crates/web.", deprecated: false,
        links: [{ target: "aa", rel: "implements" }],
      };
      const other = {
        number: "I-2", hash: "cc", type: "implementation", description: "Uses /crates/web.", deprecated: false,
        links: [{ target: "aa", rel: "related" }],
      };
      const implFile = path.join(tmp, "rules", "implementations", "rs", "i.yaml");
      writeYaml(path.join(tmp, "rules", "blueprints", "a.yaml"), { rules: [arch] });
      writeYaml(implFile, { rules: [impl, other] });
      expect(findConflicts(tmp).map(([a, i]) => [a, i])).toEqual([["A-1", "I-1"]]);
      writeYaml(implFile, { rules: [{ ...impl, deprecated: true }, other] });
      expect(findConflicts(tmp)).toEqual([]);
    });
  });
});
