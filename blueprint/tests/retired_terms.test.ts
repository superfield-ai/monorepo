// Tests for the retired terms check (ported from test_retired_terms.py).
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { findViolations } from "../retired_terms.ts";
import { copyRules, REPO, runTool, setRuleField, withTemp, writeYaml } from "./helpers.ts";

const TERMS = path.join(REPO, "retired_terms.yaml");
// The commit just before tier 1 of the blueprint capability rewrite (PRs 71 to 76).
const BEFORE_TIER_1 = "b7774f5";

/**
 * Extract rules/ of a commit into dest. BEFORE_TIER_1 predates Blueprint's import into the monorepo at blueprint/,
 * so its rules/ sits at the root of its tree. git archive run from a subdirectory archives only that subdirectory
 * and reads a pathspec relative to it, so it runs from the top level of the repository.
 */
function exportCommit(commit: string, dest: string) {
  const top = Bun.spawnSync(["git", "rev-parse", "--show-toplevel"], { cwd: REPO });
  if (top.exitCode !== 0) throw new Error(`not a git checkout: ${top.stderr}`);
  const archive = Bun.spawnSync(["git", "archive", commit, "rules"], { cwd: top.stdout.toString().trim() });
  // A missing commit fails the test. It is never a skip: the gate refuses skips (ci/report.ts).
  if (archive.exitCode !== 0) throw new Error(`${commit} is not in this clone: ${archive.stderr}`);
  const tar = Bun.spawnSync(["tar", "-x", "-C", dest], { stdin: archive.stdout });
  if (tar.exitCode !== 0) throw new Error(`tar failed: ${tar.stderr}`);
}

describe("retired terms", () => {
  test("current rules have no retired terms", () => {
    expect(findViolations(REPO)).toEqual([]);
  });

  test("rules before tier 1 fail", () => {
    withTemp((tmp) => {
      exportCommit(BEFORE_TIER_1, tmp);
      const terms = new Set(findViolations(tmp, TERMS).map(([, , , t]) => t.toLowerCase()));
      for (const t of ["leptos", "axum", "tailwind", "trunk", "sqlx", "testcontainers"]) expect(terms).toContain(t);
    });
  });

  test("defeat run: a reintroduced term fails", () => {
    withTemp((tmp) => {
      copyRules(tmp);
      const file = path.join(tmp, "rules", "implementations", "rs", "arch-rs.yaml");
      let number: unknown;
      let first = true;
      setRuleField(
        file,
        (r) => {
          const hit = first;
          if (first) number = r.get("number");
          first = false;
          return hit;
        },
        "description",
        (old) => `${old} Leptos is the UI framework.`,
      );
      expect(findViolations(tmp, TERMS)).toContainEqual(["rules/implementations/rs/arch-rs.yaml", number, "description", "Leptos"]);
    });
  });

  test("defeat run: GitHub Actions and ruleset fail", () => {
    withTemp((tmp) => {
      copyRules(tmp);
      const file = path.join(tmp, "rules", "blueprints", "process.yaml");
      let first = true;
      setRuleField(
        file,
        () => {
          const hit = first;
          first = false;
          return hit;
        },
        "description",
        (old) => `${old} A GitHub Actions workflow applies the ruleset.`,
      );
      const terms = new Set(
        findViolations(tmp, TERMS)
          .filter(([rel]) => rel === "rules/blueprints/process.yaml")
          .map(([, , , t]) => t.toLowerCase()),
      );
      expect(terms).toEqual(new Set(["github actions", "ruleset"]));
    });
  });

  test("a non-normative example and a deprecated rule are allowed", () => {
    withTemp((tmp) => {
      fs.mkdirSync(path.join(tmp, "rules", "blueprints"), { recursive: true });
      writeYaml(path.join(tmp, "rules", "implementations", "rs", "t.yaml"), {
        rules: [
          { number: "X-1", name: "a", description: "Use a driver. Example (non-normative): sqlx.", deprecated: false },
          { number: "X-2", name: "b", description: "Axum is the server.", deprecated: true },
        ],
      });
      expect(findViolations(tmp, TERMS)).toEqual([]);
    });
  });

  test("the CLI exits 1 and names the term", () => {
    withTemp((tmp) => {
      writeYaml(path.join(tmp, "rules", "blueprints", "x.yaml"), {
        rules: [{ number: "X-1", name: "a", description: "Built on Axum.", deprecated: false }],
      });
      const run = runTool("retired_terms.ts", [tmp]);
      expect(run.status).toBe(1);
      expect(run.stdout.toString()).toBe("rules/blueprints/x.yaml: X-1 description names retired term Axum\n");
    });
  });
});
