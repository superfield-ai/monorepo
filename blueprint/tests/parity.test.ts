// Byte parity with the retired Python tools. tests/fixtures/<tree>/expected/ holds what the Python tools printed,
// wrote and exited with for that tree at main 16308859, the last commit that had them. Each run here repeats it with
// the bun tool in a scratch copy and compares byte for byte. `WORK` stands for the scratch directory's path, and
// the last line of each .out file is the exit status.
//
// parity/ exercises what a YAML 1.2 loader reads differently from PyYAML: integer hashes, floats, YAML 1.1
// booleans, octal and sexagesimal numbers, merge keys, non-ASCII text, and retired terms in block, folded, plain
// multi-line and quoted scalars. parity-refusal/ holds broken rules: duplicates, missing fields, a dangling edge,
// a file with no domain, and a date that JSON cannot carry, so the export refuses it with exit 1.
// changelog/ holds rule trees after a change. Each is diffed against parity/ committed on main.
// pilot-python/ holds the Python evaluator's `--json` output for each pilot scenario (tests/scenarios), the bytes
// Platform's Blueprint audit parsed before the port. Platform's own test holds its release bundle to them too.
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { copyTools, FIXTURES, runTool, withTemp } from "./helpers.ts";

const read = (p: string) => fs.readFileSync(p, "utf8");

function outFile(run: { stdout: string; status: number }, work: string): string {
  return run.stdout.split(work).join("WORK") + `${run.status}\n`;
}

for (const tree of ["parity", "parity-refusal"]) {
  describe(`parity: ${tree}`, () => {
    const expected = (f: string) => read(path.join(FIXTURES, tree, "expected", f));
    // The steps run in order in one scratch tree, as the reference run did: graph.yaml first, so validation
    // reads the generated graph.
    const results = new Map<string, string>();
    let work = "";
    withTemp((dir) => {
      work = dir;
      fs.cpSync(path.join(FIXTURES, tree, "rules"), path.join(dir, "rules"), { recursive: true });
      copyTools(dir);
      const step = (name: string, script: string, args: string[] = []) =>
        results.set(name, outFile(runTool(path.join(dir, script), args, dir), dir));
      step("graph.out", "generate_graph.ts");
      results.set("graph.yaml", read(path.join(dir, "rules", "graph.yaml")));
      step("validate.out", "validate_rules.ts");
      step("export.out", "export_rule_records.ts", ["exp"]);
      for (const f of ["rules.jsonl", "manifest.json"]) {
        const p = path.join(dir, "exp", f);
        if (fs.existsSync(p)) results.set(f, read(p));
      }
      step("retired.out", "retired_terms.ts");
      step("paths.out", "rule_paths.ts");
      step("eval.out", "evaluate_rules.ts", ["."]);
      step("eval.json", "evaluate_rules.ts", [".", "--json", "--verbose"]);
      step("lexical.out", "lexical_baseline.ts", ["."]);
    });

    test("every expected file has a result and nothing extra was written", () => {
      expect([...results.keys()].sort()).toEqual(fs.readdirSync(path.join(FIXTURES, tree, "expected")).sort());
    });
    for (const name of fs.readdirSync(path.join(FIXTURES, tree, "expected"))) {
      test(name, () => {
        expect(work).not.toBe("");
        expect(results.get(name)).toBe(expected(name));
      });
    }
  });
}

describe("parity: the pilot scenarios' evaluator output", () => {
  const scenarios = path.join(FIXTURES, "..", "scenarios");
  for (const name of fs.readdirSync(path.join(FIXTURES, "pilot-python")).map((f) => f.replace(/\.json$/, ""))) {
    test(name, () => {
      const run = runTool("evaluate_rules.ts", [
        path.join(scenarios, name, "snapshot"),
        "--json",
        "--terms",
        path.join(FIXTURES, "..", "..", "retired_terms.yaml"),
      ]);
      expect(run.stdout).toBe(read(path.join(FIXTURES, "pilot-python", `${name}.json`)));
    });
  }
  test("every pilot scenario has its Python output", () => {
    expect(fs.readdirSync(path.join(FIXTURES, "pilot-python")).sort()).toEqual(
      fs.readdirSync(scenarios).filter((n) => fs.statSync(path.join(scenarios, n)).isDirectory()).sort().map((n) => `${n}.json`),
    );
  });
});

/** today's date as generate_changelog writes it, so the expected files can hold DATE instead. */
function today(): string {
  const d = new Date();
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

function git(cwd: string, ...args: string[]) {
  const r = Bun.spawnSync(["git", ...args], { cwd });
  if (r.exitCode !== 0) throw new Error(`git ${args.join(" ")}: ${r.stderr}`);
}

describe("parity: generate_changelog", () => {
  for (const name of ["mixed", "reuse", "none", "fresh"]) {
    test(name, () => {
      withTemp((root) => {
        // A repository whose main holds parity/ and a changelog that PyYAML wrote, with Blueprint at blueprint/.
        const bp = path.join(root, "blueprint");
        fs.mkdirSync(bp);
        git(root, "init", "-q", "-b", "main", ".");
        fs.cpSync(path.join(FIXTURES, "parity", "rules"), path.join(bp, "rules"), { recursive: true });
        fs.copyFileSync(path.join(FIXTURES, "changelog", "changelog.yaml"), path.join(bp, "rules", "changelog.yaml"));
        git(root, "add", "-A");
        git(root, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "base");
        const after = path.join(FIXTURES, "changelog", name);
        if (fs.existsSync(after)) {
          for (const d of ["blueprints", "implementations"]) fs.rmSync(path.join(bp, "rules", d), { recursive: true });
          fs.cpSync(after, path.join(bp, "rules"), { recursive: true });
        }
        if (name === "fresh") fs.rmSync(path.join(bp, "rules", "changelog.yaml"));
        copyTools(bp);
        const run = runTool(path.join(bp, "generate_changelog.ts"), [], bp);
        const out = (run.stdout + run.stderr).split(root).join("ROOT") + `exit ${run.status}\n`;
        const date = today();
        expect(out.split(date).join("DATE")).toBe(read(path.join(FIXTURES, "changelog", "expected", `${name}.out`)));
        const written = path.join(bp, "rules", "changelog.yaml");
        const expectedYaml = path.join(FIXTURES, "changelog", "expected", `${name}.changelog.yaml`);
        if (fs.statSync(expectedYaml).size === 0) expect(fs.existsSync(written)).toBe(false);
        else expect(read(written).split(`'${date}'`).join("'DATE'")).toBe(read(expectedYaml));
      });
    });
  }
});
