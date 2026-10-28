#!/usr/bin/env -S bun --no-install
// Turn the gate log into forgectl's CI test report.
//
// forgectl hands the CI command a path in FORGECTL_CI_REPORT. Whatever JSON the command
// writes there, {"collected": N, "executed": M}, becomes the test counts on the CI record.
// This script counts the PASS lines of validate_rules.ts and the tests bun test ran
// ("Ran N tests across"). Both count as collected and executed. It exits non-zero when nothing ran,
// because a gate that ran nothing is not evidence, and when a test skipped, because a skip no plan
// feature tracks is not allowed (docs/engineering-strategy.md, "Rules that keep the loop honest").
//
// Usage: report.ts LOG
import * as fs from "node:fs";
import * as path from "node:path";
import { pyJson } from "../tooling/py.ts";

export interface Counts {
  collected: number;
  executed: number;
  checks: number;
  tests: number;
  skipped: number;
}

const sum = (text: string, re: RegExp) => [...text.matchAll(re)].reduce((n, m) => n + Number(m[1]), 0);

export function counts(text: string): Counts {
  const checks = [...text.matchAll(/^\s+PASS: /gm)].length;
  const tests = sum(text, /^Ran (\d+) tests? across /gm);
  // bun test counts a skipped or todo test in "Ran N tests" and prints " N skip" and " N todo". A skip is not an
  // executed test, so it is subtracted, and main() refuses the report.
  const skipped = sum(text, /^\s*(\d+) skip$/gm) + sum(text, /^\s*(\d+) todo$/gm);
  return { collected: checks + tests, executed: checks + tests - skipped, checks, tests, skipped };
}

/**
 * Where to write the CI report. forgectl names the path under the live worktree. A CI step that runs in a
 * private clone of the commit (flowd `run-ci-private-clone`) cannot see that directory: write the same file
 * name at the clone's top, where flowd copies it back from. A path whose directory exists is used as given.
 */
export function reportTarget(p: string): string {
  const dir = path.dirname(p) || ".";
  if (fs.existsSync(dir) && fs.statSync(dir).isDirectory()) return p;
  let top = process.cwd();
  while (!fs.existsSync(path.join(top, ".git")) && path.dirname(top) !== top) top = path.dirname(top);
  if (!fs.existsSync(path.join(top, ".git"))) top = process.cwd();
  return path.join(top, path.basename(p));
}

export function main(argv: string[]): number {
  if (argv.length !== 1) {
    console.error("Turn the gate log into forgectl's CI test report.\n\nUsage: report.ts LOG");
    return 2;
  }
  const c = counts(fs.readFileSync(argv[0], "utf8"));
  console.log(`checks: ${c.checks} passed, tests: ${c.tests} ran, ${c.skipped} skipped`);
  if (c.skipped) {
    console.error("a test skipped: no plan feature tracks a skip here, so the gate fails");
    return 1;
  }
  if (c.executed === 0) {
    console.error("the log shows no executed check or test");
    return 1;
  }
  const target = process.env.FORGECTL_CI_REPORT;
  if (target) {
    const p = reportTarget(target);
    fs.writeFileSync(p, pyJson({ collected: c.collected, executed: c.executed }));
    console.log(`wrote ${p}`);
  }
  return 0;
}

if (import.meta.main) {
  process.exitCode = main(process.argv.slice(2));
}
