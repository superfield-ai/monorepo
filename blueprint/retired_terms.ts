#!/usr/bin/env -S bun --no-install
// Check rule text against the retired terms list in retired_terms.yaml.
//
//     bun retired_terms.ts [ROOT]
//
// ROOT holds the rules/ directory (default: this script's directory). Prints one line per retired term in
// normative rule text and exits 1 when there is one, else 0.
import * as path from "node:path";
import {
  beforeFirst,
  pyGet,
  pyGlob,
  pyList,
  pyOr,
  pySorted,
  pySplitWhitespace,
  pyStr,
  pyTruthy,
  readText,
  relpath,
  reEscape,
  splitlines,
  PY_WORD_BOUNDARY,
  wordPattern,
} from "./tooling/py.ts";
import { ruleFieldMarks, safeLoad, type Marks, type Py } from "./tooling/pyyaml.ts";

export const HERE = import.meta.dir;
export const NON_NORMATIVE = "Example (non-normative)";
export const FIELDS = ["name", "description", "problem", "solution", "tradeoffs"] as const;

/** The part of a field before the first non-normative example marker. */
export function normativeText(text: string): string {
  return beforeFirst(text, NON_NORMATIVE);
}

/** 1-based line of the first line in the node's span that holds the term, else the node's start. */
function lineOf(lines: string[], node: Marks, term: string): number {
  const first = node.startLine;
  const last = Math.min(node.endLine, lines.length - 1);
  for (const needle of [term, pySplitWhitespace(term)[0]]) {
    const pattern = new RegExp(`${PY_WORD_BOUNDARY}${reEscape(needle)}${PY_WORD_BOUNDARY}`, "iu");
    for (let i = first; i <= last; i++) {
      if (pattern.test(lines[i])) return i + 1;
    }
  }
  return first + 1;
}

export interface Detail {
  file: string;
  line: number;
  scope: string;
  rule: Py;
  field: string;
  term: string;
}

/**
 * One record per retired term in normative text: file, line, scope, rule, field, term.
 * The first line in the field that holds the term is the line reported. Normative text comes before any
 * non-normative marker, so that first line is the normative one.
 */
export function findViolationDetails(root: string, termsFile?: string | null): Detail[] {
  termsFile = termsFile || path.join(HERE, "retired_terms.yaml");
  const scopes = pyList(pyGet(safeLoad(readText(termsFile)), "scopes"));
  const found = new Map<string, { key: unknown[]; detail: Detail }>();
  for (const scope of scopes) {
    const terms = pyList(pyGet(scope, "terms")).map(pyStr);
    const pattern = wordPattern(terms);
    const paths = pySorted(new Set(pyList(pyGet(scope, "files")).flatMap((g) => pyGlob(root, pyStr(g)))));
    for (const file of paths) {
      const text = readText(file);
      const data = safeLoad(text);
      const rel = relpath(file, root);
      const lines = splitlines(text);
      const nodes = ruleFieldMarks(text);
      const rules = pyList(pyOr(pyGet(pyOr(data, new Map()), "rules", []), []));
      rules.forEach((rule, index) => {
        if (pyTruthy(pyGet(rule, "deprecated"))) return;
        for (const field of FIELDS) {
          const text = pyGet(rule, field);
          if (typeof text !== "string") continue;
          for (const match of normativeText(text).matchAll(pattern)) {
            const key = [rel, pyGet(rule, "number", "?"), field, match[0]];
            const id = JSON.stringify(key.map((k) => [typeof k, String(k)]));
            if (found.has(id)) continue;
            const node = index < nodes.length ? nodes[index].get(field) : undefined;
            const line = node !== undefined ? lineOf(lines, node, match[0]) : 1;
            found.set(id, {
              key,
              detail: { file: rel, line, scope: pyStr(pyGet(scope, "name")), rule: key[1] as Py, field, term: match[0] },
            });
          }
        }
      });
    }
  }
  return pySorted(found.values(), (v) => v.key).map((v) => v.detail);
}

export type Violation = [file: string, rule: Py, field: string, term: string];

/** (relative file, rule number, field, term) for each retired term in normative text. */
export function findViolations(root: string, termsFile?: string | null): Violation[] {
  const seen = new Map<string, Violation>();
  for (const d of findViolationDetails(root, termsFile)) {
    const v: Violation = [d.file, d.rule, d.field, d.term];
    seen.set(JSON.stringify(v.map((k) => [typeof k, String(k)])), v);
  }
  return pySorted(seen.values());
}

if (import.meta.main) {
  const root = process.argv.length > 2 ? process.argv[2] : HERE;
  const found = findViolations(root);
  for (const [rel, number, field, term] of found) {
    console.log(`${rel}: ${pyStr(number)} ${field} names retired term ${term}`);
  }
  process.exitCode = found.length ? 1 : 0;
}

