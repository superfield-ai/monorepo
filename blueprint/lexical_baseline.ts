#!/usr/bin/env -S bun --no-install
// Lexical baseline for the deterministic evaluator: pick rules by keyword.
//
// It flags every rule whose text names a retired term anywhere. It ignores scope, deprecation, and
// the non-normative example marker, so it is the naive keyword search the evaluator must beat.
//
//     bun lexical_baseline.ts SNAPSHOT
import * as path from "node:path";
import { FIELDS } from "./retired_terms.ts";
import { pyGet, pyGlob, pyList, pyOr, pySorted, pyStr, readText, relpath, wordPattern } from "./tooling/py.ts";
import { safeLoad } from "./tooling/pyyaml.ts";

const HERE = import.meta.dir;

export function keywords(termsFile?: string | null): string[] {
  const scopes = pyList(pyGet(safeLoad(readText(termsFile || path.join(HERE, "retired_terms.yaml"))), "scopes"));
  return pySorted(new Set(scopes.flatMap((s) => pyList(pyGet(s, "terms")).map(pyStr))));
}

/** Sorted [file, rule number, term] for each rule that contains a keyword. */
export function baseline(snapshot: string, termsFile?: string | null): [string, string, string][] {
  const pattern = wordPattern(keywords(termsFile));
  const found = new Map<string, [string, string, string]>();
  for (const file of pyGlob(snapshot, "rules/**/*.yaml", true)) {
    const data = pyOr(safeLoad(readText(file)), new Map());
    for (const rule of pyList(pyOr(pyGet(data, "rules", []), []))) {
      for (const field of FIELDS) {
        const text = pyGet(rule, field);
        if (typeof text !== "string") continue;
        for (const m of text.matchAll(pattern)) {
          const t: [string, string, string] = [relpath(file, snapshot), pyStr(pyGet(rule, "number", "?")), m[0]];
          found.set(JSON.stringify(t), t);
        }
      }
    }
  }
  return pySorted(found.values());
}

if (import.meta.main) {
  const out = baseline(process.argv[2]).map(([rel, number, term]) => `${rel}: ${number} names ${term}\n`);
  process.stdout.write(out.join(""));
}
