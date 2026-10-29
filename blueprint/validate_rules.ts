#!/usr/bin/env -S bun --no-install
// Validate the YAML rule system.
//
//     bun validate_rules.ts
//
// Runs nine checks on rules/ beside this script, prints PASS or FAIL for each, and exits 1 on any failure.
import * as path from "node:path";
import { findConflicts } from "./rule_paths.ts";
import { findViolations } from "./retired_terms.ts";
import {
  pyEq,
  pyGet,
  pyGlob,
  pyJoin,
  pyList,
  pyOr,
  pyRepr,
  pySorted,
  pyStr,
  pyTruthy,
  PyTuple,
  PyTypeError,
  readText,
  relpath,
} from "./tooling/py.ts";
import { safeLoad, type Py } from "./tooling/pyyaml.ts";

const RULES_DIR = pyJoin(import.meta.dir, "rules");
const out: string[] = [];
const print = (line = "") => out.push(line);
const passed: string[] = [];
const failed: string[] = [];

function ok(msg: string) {
  passed.push(msg);
  print(`  PASS: ${msg}`);
}

function fail(msg: string) {
  failed.push(msg);
  print(`  FAIL: ${msg}`);
}

const base = (f: string) => f.split("/").pop()!;

function run(): number {
  // 1. Parse all YAML files
  print("=== 1. YAML Parsing ===");
  const allFiles = pySorted([
    ...pyGlob(RULES_DIR, "blueprints/*.yaml"),
    ...pyGlob(RULES_DIR, "implementations/**/*.yaml", true),
  ]);
  if (!allFiles.length) fail(`No rule files found under ${RULES_DIR}`);
  const fileData = new Map<string, Py>();
  const parseErrors: [string, string][] = [];
  for (const f of allFiles) {
    try {
      fileData.set(f, safeLoad(readText(f)));
    } catch (e) {
      parseErrors.push([f, (e as Error).message]);
    }
  }
  if (parseErrors.length) {
    fail(`${parseErrors.length} files failed to parse`);
    for (const [f, e] of parseErrors) print(`    ${f}: ${e}`);
  } else {
    ok(`All ${allFiles.length} YAML files parse correctly`);
  }

  // Collect all rules
  const allRules: [string, Py][] = [];
  const allHashes = new Map<unknown, [string, Py][]>(); // hash -> [(file, number)]
  const numberToHash = new Map<unknown, Py>();
  for (const [f, data] of fileData) {
    for (const rule of pyList(pyGet(data, "rules", []))) {
      allRules.push([f, rule]);
      const h = pyGet(rule, "hash");
      const num = pyGet(rule, "number");
      if (pyTruthy(h)) {
        if (!allHashes.has(h)) allHashes.set(h, []);
        allHashes.get(h)!.push([f, num]);
      }
      if (pyTruthy(num) && pyTruthy(h)) numberToHash.set(num, h);
    }
  }
  const locsRepr = (locs: [string, Py][]) => pyRepr(locs.map(([f, n]) => new PyTuple(f, n)) as never);

  // 2. Duplicate hashes
  print("\n=== 2. Duplicate Hashes ===");
  const dupHashes = [...allHashes].filter(([, locs]) => locs.length > 1);
  if (dupHashes.length) {
    fail(`${dupHashes.length} duplicate hashes found`);
    for (const [h, locs] of dupHashes.slice(0, 20)) print(`    ${pyStr(h)}: ${locsRepr(locs)}`);
  } else {
    ok(`No duplicate hashes across ${allHashes.size} rules`);
  }

  // 3. Duplicate numbers within domain-category
  print("\n=== 3. Duplicate Numbers per Domain-Category ===");
  const numbersSeen = new Map<string, { num: Py; files: string[] }>();
  for (const [f, rule] of allRules) {
    const num = pyGet(rule, "number", "");
    if (typeof num !== "string") throw new PyTypeError(`'${typeof num}' object has no attribute 'rsplit'`);
    // Domain-category = prefix before final numeric segment (e.g. ARCH-T from ARCH-T-001)
    const cut = num.lastIndexOf("-");
    const prefix = cut >= 0 ? num.slice(0, cut) : num;
    const key = JSON.stringify([prefix, num]);
    if (!numbersSeen.has(key)) numbersSeen.set(key, { num, files: [] });
    numbersSeen.get(key)!.files.push(f);
  }
  const dupNumbers = [...numbersSeen.values()].filter((v) => v.files.length > 1);
  if (dupNumbers.length) {
    fail(`${dupNumbers.length} duplicate numbers found`);
    for (const { num, files } of dupNumbers.slice(0, 20)) print(`    ${pyStr(num)} in ${pyRepr(files.map(base))}`);
  } else {
    ok("No duplicate numbers within any domain-category pair");
  }

  // 4. All edge targets exist
  print("\n=== 4. Edge Target Validation ===");
  const brokenEdges: [Py, Py, string, string][] = [];
  for (const [f, rule] of allRules) {
    for (const link of pyList(pyOr(pyGet(rule, "links", []), []))) {
      if (link instanceof Map) {
        const target = pyGet(link, "target");
        if (pyTruthy(target) && !allHashes.has(target)) brokenEdges.push([pyGet(rule, "number"), target, f, "hash"]);
      } else if (typeof link === "string") {
        if (!numberToHash.has(link)) brokenEdges.push([pyGet(rule, "number"), link, f, "number"]);
      }
    }
  }
  if (brokenEdges.length) {
    fail(`${brokenEdges.length} broken edge references`);
    for (const [num, target, f, kind] of brokenEdges.slice(0, 20)) {
      print(`    ${pyStr(num)} -> ${pyStr(target)} (${kind} ref, in ${base(f)})`);
    }
  } else {
    ok("All edge targets resolve to existing nodes");
  }

  // 5. Graph node count matches
  print("\n=== 5. Graph Node Count ===");
  const graph = safeLoad(readText(`${RULES_DIR}/graph.yaml`));
  const declaredCount = pyGet(graph, "rule_count", 0);
  const actualCount = allRules.length;
  const graphNodes = pyGet(graph, "nodes", new Map());
  if (!(graphNodes instanceof Map)) throw new PyTypeError("graph.yaml nodes is not a mapping");
  const graphNodeCount = graphNodes.size;
  if (pyEq(declaredCount, actualCount)) ok(`rule_count (${pyStr(declaredCount)}) matches actual rule count`);
  else fail(`rule_count is ${pyStr(declaredCount)} but actual rules = ${actualCount}`);
  if (graphNodeCount === actualCount) ok(`graph nodes (${graphNodeCount}) matches actual rule count`);
  else fail(`graph has ${graphNodeCount} nodes but source files have ${actualCount} rules`);

  // 6. Graph <-> source file consistency
  print("\n=== 6. Graph <-> Source Consistency ===");
  const inGraphNotSource = [...graphNodes.keys()].filter((h) => !allHashes.has(h));
  const inSourceNotGraph = [...allHashes.keys()].filter((h) => !graphNodes.has(h));
  if (inGraphNotSource.length) {
    fail(`${inGraphNotSource.length} nodes in graph.yaml but not in source files`);
    for (const h of pySorted(inGraphNotSource, pyStr).slice(0, 20)) {
      const node = graphNodes.get(h);
      print(`    ${pyStr(h)}: ${pyStr(Array.isArray(node) ? node[0] : node)}`);
    }
  } else {
    ok("All graph nodes exist in source files");
  }
  if (inSourceNotGraph.length) {
    fail(`${inSourceNotGraph.length} nodes in source files but not in graph.yaml`);
    for (const h of pySorted(inSourceNotGraph, pyStr).slice(0, 20)) {
      const locs = allHashes.get(h)!;
      print(`    ${pyStr(h)}: ${pyStr(locs[0][1])} (in ${base(locs[0][0])})`);
    }
  } else {
    ok("All source nodes exist in graph.yaml");
  }

  // 7. Rule record format
  print("\n=== 7. Rule Record Format ===");
  const REQUIRED_FIELDS = ["number", "hash", "name", "type", "description", "deprecated"];
  const formatErrors: string[] = [];
  for (const [f, data] of fileData) {
    const rel = relpath(f, RULES_DIR);
    const isDict = data instanceof Map;
    const meta = isDict ? data.get("meta") : undefined;
    if (!isDict || !(meta instanceof Map) || !pyTruthy(meta.get("domain"))) formatErrors.push(`${rel}: missing meta.domain`);
    const rules = isDict ? data.get("rules") : null;
    if (!Array.isArray(rules) || !rules.length) {
      formatErrors.push(`${rel}: missing or empty rules list`);
      continue;
    }
    for (const rule of rules) {
      if (!(rule instanceof Map)) throw new PyTypeError("argument of type is not iterable");
      const missing = REQUIRED_FIELDS.filter((k) => !rule.has(k));
      if (missing.length) {
        formatErrors.push(`${rel}: ${pyStr(pyGet(rule, "number", pyGet(rule, "name", "?")))} missing ${missing.join(", ")}`);
      }
    }
  }
  if (formatErrors.length) {
    fail(`${formatErrors.length} rule record format errors`);
    for (const e of formatErrors.slice(0, 20)) print(`    ${e}`);
  } else {
    ok("Every rule file has meta.domain and every rule record has number, hash, name, type, description, deprecated");
  }

  // 8. Retired terms
  print("\n=== 8. Retired Terms ===");
  const termViolations = findViolations(path.dirname(RULES_DIR));
  if (termViolations.length) {
    fail(`${termViolations.length} retired terms in normative rule text`);
    for (const [rel, number, field, term] of termViolations.slice(0, 20)) {
      print(`    ${rel}: ${pyStr(number)} ${field} names retired term ${term}`);
    }
  } else {
    ok("No retired term appears in normative rule text (see retired_terms.yaml)");
  }

  // 9. Rule path consistency
  print("\n=== 9. Rule Path Consistency ===");
  const pathConflicts = findConflicts(path.dirname(RULES_DIR));
  if (pathConflicts.length) {
    fail(`${pathConflicts.length} architecture rules contradicted by an implementation rule's paths`);
    for (const [arch, impl, clash, rel] of pathConflicts.slice(0, 20)) {
      print(`    ${pyStr(arch)} against ${pyStr(impl)}: ${pyStr(impl)} does not cover ${clash.join(", ")} (${rel})`);
    }
  } else {
    ok("No implementation rule contradicts the directory paths of an architecture rule it implements");
  }

  // Summary
  print("\n" + "=".repeat(60));
  print(`PASSED: ${passed.length}`);
  print(`FAILED: ${failed.length}`);
  if (failed.length) {
    print("\nFailures:");
    for (const f of failed) print(`  - ${f}`);
    return 1;
  }
  print("\nAll checks passed!");
  return 0;
}

// Python printed each line as it went, so a crash midway still showed the lines before it.
let status = 1;
try {
  status = run();
} finally {
  process.stdout.write(out.map((l) => l + "\n").join(""));
}
process.exitCode = status;
