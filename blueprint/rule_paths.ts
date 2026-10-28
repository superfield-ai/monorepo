#!/usr/bin/env -S bun --no-install
// Check that an implementation rule does not contradict the directory paths an architecture rule fixes.
//
// An architecture rule's description may fix absolute directory paths (such as /apps/web). A rule
// linked to it with `rel: implements` that fixes absolute paths of its own must keep them consistent:
// every path the architecture rule fixes must equal, contain, or sit inside one of the implementation
// rule's paths. A path the implementation rule does not cover contradicts the architecture rule.
// Roles named without a path (ARCH-A-001 since PR 77) fix nothing, so they cannot conflict.
//
//     bun rule_paths.ts
//
// Prints one line per conflict and exits 1 when there is one, else 0. It is check 9 of validate_rules.ts.
import { beforeFirst, PY_SPACE, pyGet, pyGlob, pyList, pyOr, pySorted, pyStr, pyTruthy, readText, relpath } from "./tooling/py.ts";
import { safeLoad, type Py } from "./tooling/pyyaml.ts";

// A path starts at a slash after whitespace, an opening bracket, or the start, so "and/or" and URLs
// do not match. Segments are lowercase words with digits, dashes, dots, and underscores.
// Python's \s and \w on str: Unicode whitespace (str.isspace) and Unicode letters, numbers and underscore.
const S = PY_SPACE;
const W = "[\\p{L}\\p{N}_]";
const PATH_RE = new RegExp(`(?:(?<=${S})|(?<=[(\\[,;])|^)(/[a-z0-9](?:${W}|[.-])*(?:/(?:${W}|[.-])+)*)`, "gu");
export const NON_NORMATIVE = "Example (non-normative)";

/** The absolute directory paths named in the normative part of a description. */
export function pathsIn(text: unknown): Set<string> {
  if (typeof text !== "string") return new Set();
  const normative = beforeFirst(text, NON_NORMATIVE);
  return new Set([...normative.matchAll(PATH_RE)].map((m) => m[1].replace(/\.+$/, "")));
}

function covered(p: string, others: Set<string>): boolean {
  for (const o of others) {
    if (o === p || o.startsWith(p + "/") || p.startsWith(o + "/")) return true;
  }
  return false;
}

export type Conflict = [arch: Py, impl: Py, clash: string[], file: string];

/**
 * [architecture number, implementation number, uncovered paths, file] per conflict.
 * root holds the rules/ directory. Deprecated rules are skipped on both sides.
 */
export function findConflicts(root: string): Conflict[] {
  const files = pySorted([
    ...pyGlob(root, "rules/blueprints/*.yaml"),
    ...pyGlob(root, "rules/implementations/**/*.yaml", true),
  ]);
  const rules: [string, Py][] = [];
  for (const file of files) {
    const data = pyOr(safeLoad(readText(file)), new Map());
    for (const rule of pyList(pyOr(pyGet(data, "rules", []), []))) rules.push([relpath(file, root), rule]);
  }
  const byHash = new Map<unknown, Py>();
  for (const [, r] of rules) {
    const h = pyGet(r, "hash");
    if (pyTruthy(h)) byHash.set(h, r);
  }
  const found: Conflict[] = [];
  for (const [rel, impl] of rules) {
    if (pyTruthy(pyGet(impl, "deprecated"))) continue;
    const implPaths = pathsIn(pyGet(impl, "description"));
    if (!implPaths.size) continue;
    for (const link of pyList(pyOr(pyGet(impl, "links", []), []))) {
      if (!(link instanceof Map) || pyGet(link, "rel") !== "implements") continue;
      const arch = byHash.get(pyGet(link, "target"));
      if (!pyTruthy(arch) || pyTruthy(pyGet(arch, "deprecated")) || pyGet(arch, "type") !== "architecture") continue;
      const clash = pySorted([...pathsIn(pyGet(arch, "description"))].filter((p) => !covered(p, implPaths)));
      if (clash.length) found.push([pyGet(arch, "number", "?"), pyGet(impl, "number", "?"), clash, rel]);
    }
  }
  return found;
}

if (import.meta.main) {
  const conflicts = findConflicts(import.meta.dir);
  const out = conflicts.map(([arch, impl, clash, rel]) => `${pyStr(arch)} against ${pyStr(impl)}: ${clash.join(", ")} (${rel})\n`);
  process.stdout.write(out.join(""));
  process.exitCode = conflicts.length ? 1 : 0;
}
