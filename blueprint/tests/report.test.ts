// Tests for ci/report.ts: the counts forgectl records, and the refusals that keep the gate honest.
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { counts } from "../ci/report.ts";
import { runTool, withTemp } from "./helpers.ts";

const PASSING = `== rule validation
  PASS: All 3 YAML files parse correctly
  PASS: No duplicate hashes across 6 rules

== unit tests
bun test v1.3.14

 4 pass
 0 fail
 9 expect() calls
Ran 4 tests across 2 files. [1.00s]
`;

function report(log: string, env: Record<string, string> = {}) {
  return withTemp((dir) => {
    const file = path.join(dir, "log");
    fs.writeFileSync(file, log);
    const target = path.join(dir, "report.json");
    const run = runTool("ci/report.ts", [file], undefined, { FORGECTL_CI_REPORT: target, ...env });
    return { ...run, written: fs.existsSync(target) ? fs.readFileSync(target, "utf8") : null };
  });
}

describe("ci report", () => {
  test("counts checks and bun tests", () => {
    expect(counts(PASSING)).toEqual({ collected: 6, executed: 6, checks: 2, tests: 4, skipped: 0 });
  });

  test("writes the counts forgectl reads, as json.dump wrote them", () => {
    const run = report(PASSING);
    expect(run.status).toBe(0);
    expect(run.written).toBe('{"collected": 6, "executed": 6}');
    expect(run.stdout).toStartWith("checks: 2 passed, tests: 4 ran, 0 skipped\n");
  });

  test("defeat run: a skipped test fails the gate", () => {
    const log = PASSING.replace(" 0 fail", " 1 skip\n 0 fail").replace("Ran 4 tests", "Ran 5 tests");
    expect(counts(log)).toMatchObject({ tests: 5, skipped: 1, executed: 6 });
    const run = report(log);
    expect(run.status).toBe(1);
    expect(run.stderr).toContain("a test skipped");
    expect(run.written).toBeNull();
  });

  test("defeat run: a todo test fails the gate", () => {
    const run = report(PASSING.replace(" 0 fail", " 2 todo\n 0 fail").replace("Ran 4 tests", "Ran 6 tests"));
    expect(run.status).toBe(1);
    expect(run.written).toBeNull();
  });

  test("a log with nothing executed fails the gate", () => {
    const run = report("== rule validation\nnothing\n");
    expect(run.status).toBe(1);
    expect(run.stderr).toContain("no executed check or test");
  });

  test("a wrong argument count exits 2", () => {
    expect(runTool("ci/report.ts", []).status).toBe(2);
  });

  test("a report path whose directory is gone is written at the checkout's top", () => {
    withTemp((dir) => {
      fs.mkdirSync(path.join(dir, ".git"));
      fs.mkdirSync(path.join(dir, "sub"));
      const log = path.join(dir, "log");
      fs.writeFileSync(log, PASSING);
      const run = runTool(path.resolve(import.meta.dir, "..", "ci", "report.ts"), [log], path.join(dir, "sub"), {
        FORGECTL_CI_REPORT: path.join(dir, "missing", "r.json"),
      });
      expect(run.status).toBe(0);
      expect(fs.readFileSync(path.join(dir, "r.json"), "utf8")).toBe('{"collected": 6, "executed": 6}');
    });
  });

  test("the real bun test summary of a skipped test is caught", () => {
    withTemp((dir) => {
      fs.writeFileSync(path.join(dir, "s.test.ts"), 'import { test } from "bun:test";\ntest("a", () => {});\ntest.skip("b", () => {});\n');
      const r = Bun.spawnSync([process.execPath, "test", "./s.test.ts"], { cwd: dir });
      const log = r.stdout.toString() + r.stderr.toString();
      expect(r.exitCode).toBe(0);
      expect(counts(log)).toMatchObject({ tests: 2, skipped: 1, executed: 1 });
    });
  });
});
