#!/usr/bin/env -S bun --no-install
// Deterministic evaluator: run the machine-checkable checks on a snapshot and report findings.
//
// A snapshot is a directory. The first check, retired-terms, reads the snapshot's `rules/` tree.
// Only checks with an unambiguous machine-checkable predicate are registered in CHECKS. Every rule
// of the snapshot's catalog that no check covers is reported as "not evaluated", never as passed.
// Every finding carries `deterministic: true`, so a later model finding can be told apart.
//
//     bun evaluate_rules.ts SNAPSHOT [--json] [--verbose] [--terms FILE]
//     bun evaluate_rules.ts --runtime
//
// Exit status: 0 with no findings, 1 with findings, 2 on a bad snapshot or bad arguments.
// --runtime prints the bun and yaml versions this file runs with, as JSON, and evaluates nothing. Platform's
// Blueprint executor records them (platform/src/blueprint.rs). The Python evaluator had no such flag.
// The --json output is the retired evaluate_rules.py's byte for byte: json.dump(indent=2, sort_keys=True).
import * as fs from "node:fs";
import { parseArgs } from "node:util";
import { findViolationDetails } from "./retired_terms.ts";
import { pyGet, pyGlob, pyJson, pyList, pyOr, pySorted, pyStr, readText, relpath } from "./tooling/py.ts";
import { safeLoad } from "./tooling/pyyaml.ts";
import yamlPackage from "yaml/package.json" with { type: "json" };

export const DETERMINISTIC = true;
export const NOT_EVALUATED_REASON = "no machine-checkable predicate";

export interface Finding {
  rule_id: string;
  file: string;
  line: number;
  rule_ref: string;
  subject: string;
  evidence: string;
  deterministic?: boolean;
  source?: string;
}

/** Retired terms in normative rule text. The rule reference is the policy entry that bans the term. */
export function checkRetiredTerms(snapshot: string, termsFile?: string | null): Finding[] {
  return findViolationDetails(snapshot, termsFile).map((d) => ({
    rule_id: "retired-terms",
    file: d.file,
    line: d.line,
    rule_ref: `retired_terms.yaml#scopes/${d.scope}`,
    subject: `${pyStr(d.rule)}.${d.field}`,
    evidence: d.term,
  }));
}

export interface Check {
  run: (snapshot: string, termsFile?: string | null) => Finding[];
  /** The catalog rule numbers the check decides. */
  covers: string[];
}

// A check that decides a catalog rule lists the rule's number in "covers". retired-terms is a
// hygiene check on rule text and decides no catalog rule.
export const CHECKS: Record<string, Check> = {
  "retired-terms": { run: checkRetiredTerms, covers: [] },
};

/** [number, file] for every rule in the snapshot's rules/ tree. */
export function catalogRules(snapshot: string): [string, string][] {
  const rules: [string, string][] = [];
  const paths = [
    ...pyGlob(snapshot, "rules/blueprints/*.yaml"),
    ...pyGlob(snapshot, "rules/implementations/**/*.yaml", true),
  ];
  for (const file of pySorted(paths)) {
    const data = pyOr(safeLoad(readText(file)), new Map());
    for (const rule of pyList(pyOr(pyGet(data, "rules", []), []))) {
      rules.push([pyStr(pyGet(rule, "number", "?")), relpath(file, snapshot)]);
    }
  }
  return rules;
}

export interface Result {
  findings: Finding[];
  checks: { id: string; status: string; findings: number }[];
  not_evaluated: { rule: string; file: string; status: string; reason: string }[];
}

export function evaluate(snapshot: string, termsFile?: string | null): Result {
  const findings: Finding[] = [];
  const checks: Result["checks"] = [];
  const covered = new Set<string>();
  for (const id of pySorted(Object.keys(CHECKS))) {
    const check = CHECKS[id];
    const found = check.run(snapshot, termsFile);
    for (const f of found) {
      f.deterministic = DETERMINISTIC;
      f.source = "deterministic";
    }
    findings.push(...found);
    for (const c of check.covers) covered.add(c);
    checks.push({ id, status: "evaluated", findings: found.length });
  }
  const sorted = pySorted(findings, (f) => [f.file, f.line, f.rule_id, f.subject, f.evidence]);
  // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) EDIT: when catalogRules(snapshot) is empty (no
  // rules/ tree), report that nothing was evaluated as a failure (a finding or an error the CLI exits non-zero on),
  // instead of an empty not_evaluated list that reads as complete (SUITE-8).
  // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) TEST: `an empty snapshot fails as nothing evaluated`
  // in tests/evaluate_rules.test.ts.
  const notEvaluated = catalogRules(snapshot)
    .filter(([number]) => !covered.has(number))
    .map(([rule, file]) => ({ rule, file, status: "not evaluated", reason: NOT_EVALUATED_REASON }));
  return { findings: sorted, checks, not_evaluated: notEvaluated };
}

const USAGE = "usage: evaluate_rules.ts [-h] [--json] [--verbose] [--terms TERMS] [--runtime] snapshot";
const HELP = `${USAGE}

Deterministic evaluator: run the machine-checkable checks on a snapshot and report findings.

positional arguments:
  snapshot       snapshot directory

options:
  -h, --help     show this help message and exit
  --json         print the full result as JSON
  --verbose      list every rule that was not evaluated
  --terms TERMS  retired terms file (default: retired_terms.yaml beside this script)
  --runtime      print the bun and yaml versions as JSON and evaluate nothing`;

export function main(argv: string[]): number {
  let args;
  try {
    args = parseArgs({
      args: argv,
      allowPositionals: true,
      options: {
        json: { type: "boolean" },
        verbose: { type: "boolean" },
        terms: { type: "string" },
        help: { type: "boolean", short: "h" },
        runtime: { type: "boolean" },
      },
    });
  } catch (e) {
    console.error(`${USAGE}\nevaluate_rules.ts: error: ${(e as Error).message}`);
    return 2;
  }
  if (args.values.help) {
    console.log(HELP);
    return 0;
  }
  if (args.values.runtime) {
    if (args.positionals.length || args.values.json || args.values.verbose || args.values.terms !== undefined) {
      console.error(`${USAGE}\nevaluate_rules.ts: error: --runtime takes no other argument`);
      return 2;
    }
    process.stdout.write(pyJson({ bun: Bun.version, yaml: yamlPackage.version }) + "\n");
    return 0;
  }
  if (args.positionals.length !== 1) {
    const why = args.positionals.length ? `unrecognized arguments: ${args.positionals.slice(1).join(" ")}` : "the following arguments are required: snapshot";
    console.error(`${USAGE}\nevaluate_rules.ts: error: ${why}`);
    return 2;
  }
  const snapshot = args.positionals[0];
  let isDir = false;
  try {
    isDir = fs.statSync(snapshot).isDirectory();
  } catch {
    isDir = false;
  }
  if (!isDir) {
    console.error(`evaluate_rules: ${snapshot} is not a directory`);
    return 2;
  }
  const result = evaluate(snapshot, args.values.terms);
  const out: string[] = [];
  if (args.values.json) {
    out.push(pyJson(result, { indent: 2, sortKeys: true }));
  } else {
    for (const f of result.findings) {
      out.push(`[deterministic] ${f.rule_id} ${f.file}:${f.line} ${f.rule_ref} ${f.subject} names ${f.evidence}`);
    }
    for (const c of result.checks) out.push(`check ${c.id}: evaluated, ${c.findings} findings`);
    const ne = result.not_evaluated;
    out.push(`not evaluated: ${ne.length} rules (${NOT_EVALUATED_REASON})`);
    if (args.values.verbose) {
      for (const r of ne) out.push(`not evaluated: ${r.rule} ${r.file}`);
    }
  }
  process.stdout.write(out.join("\n") + "\n");
  // SCOUT(blueprint-engine-fails-closed-and-bounds-rule-disclosure) EDIT: exit non-zero when catalogRules(snapshot) is
  // empty, so the CLI fails on a snapshot with nothing evaluated. Platform (platform/src/blueprint.rs, the
  // `Some(0 | 1)` check) reads 1 as findings and anything else as evaluator_failed; pick 1 with a finding, or 2.
  return result.findings.length ? 1 : 0;
}

if (import.meta.main) {
  process.exitCode = main(process.argv.slice(2));
}
