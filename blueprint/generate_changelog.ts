#!/usr/bin/env -S bun --no-install
// Generate a changelog entry by diffing rule YAML files against a base branch.
//
//     bun generate_changelog.ts [base_branch]
//
// Defaults to 'main' if no branch is specified. Compares the current working tree
// against the base branch to detect added, removed, deprecated, and modified rules.
// Also enforces the append-only numbering invariant: no rule number that existed in
// the base branch may be reused with a different hash.
//
// Outputs:
//     - Prints the changelog entry to stdout
//     - Appends it to rules/changelog.yaml
//     - Exits non-zero if number reuse is detected
//
// The retired generate_changelog.py rewrote the whole file with PyYAML's dump. This tool appends the new
// entry instead. The bytes are the same because the file is PyYAML's own output (it round-trips unchanged),
// and the new entry is written the way PyYAML writes it. A changelog.yaml whose last top-level key is not
// `entries` is refused, because appending would put the entry in the wrong place.
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import { Document } from "yaml";
import {
  fnmatch,
  PY_SPACE,
  pyEq,
  pyGet,
  pyGlob,
  pyJoin,
  pyList,
  pySorted,
  pyStr,
  pyTruthy,
  readText,
  splitlines,
} from "./tooling/py.ts";
import { safeLoad, YamlError, type Py } from "./tooling/pyyaml.ts";

const RULES_DIR = pyJoin(import.meta.dir, "rules");
const CHANGELOG_PATH = pyJoin(RULES_DIR, "changelog.yaml");
const RULE_GLOBS = ["blueprints/*.yaml", "implementations/**/*.yaml"];

type Rule = Map<unknown, Py>;
type RuleSet = { rules: Map<unknown, Rule>; numbers: Map<unknown, unknown>; byNumber: Map<unknown, Rule> };

/** True when the repo-relative path is a rule YAML file (fnmatch, where `*` also matches `/`). */
export function isRuleFile(relpath: string): boolean {
  if (!relpath.startsWith("rules/")) return false;
  const candidate = relpath.slice("rules/".length);
  return RULE_GLOBS.some((p) => fnmatch(candidate, p));
}

/** Parse YAML text and return {hash: rule} for all rules. Text that does not parse holds no rules. */
export function parseRulesFromText(text: string): Map<unknown, Rule> {
  let data: Py;
  try {
    data = safeLoad(text);
  } catch (e) {
    if (e instanceof YamlError) return new Map();
    throw e;
  }
  const rules = new Map<unknown, Rule>();
  if (!pyTruthy(data) || !(data instanceof Map ? data.has("rules") : pyContains(data, "rules"))) return rules;
  for (const rule of pyList(pyGet(data, "rules", []))) {
    const h = pyGet(rule, "hash");
    if (pyTruthy(h)) rules.set(h, rule as Rule);
  }
  return rules;
}

/** `x in value` for a loaded value that is not a mapping. */
function pyContains(value: Py, x: string): boolean {
  if (typeof value === "string") return value.includes(x);
  if (Array.isArray(value)) return value.some((v) => pyEq(v, x));
  return false;
}

function emptySet(): RuleSet {
  return { rules: new Map(), numbers: new Map(), byNumber: new Map() };
}

function addRules(set: RuleSet, fileRules: Map<unknown, Rule>) {
  for (const [h, rule] of fileRules) {
    set.rules.set(h, rule);
    const num = pyGet(rule, "number");
    if (pyTruthy(num)) {
      set.numbers.set(num, h);
      set.byNumber.set(num, rule);
    }
  }
}

function git(args: string[]): { ok: boolean; out: string } {
  const r = spawnSync("git", args, { encoding: "utf8", maxBuffer: 1 << 30 });
  if (r.error) throw r.error;
  return { ok: r.status === 0, out: r.stdout };
}

/** Read all rule files from the base branch via git show. */
export function getBaseRules(baseBranch: string): RuleSet {
  const set = emptySet();
  // Blueprint lives in a subdirectory of the monorepo, so `git show` needs the
  // path from the repository root. The prefix is empty in a standalone checkout.
  const prefixRun = git(["rev-parse", "--show-prefix"]);
  if (!prefixRun.ok) throw new Error("git rev-parse --show-prefix failed");
  const prefix = prefixRun.out.trim();
  const ls = git(["ls-tree", "-r", "--name-only", baseBranch, "rules"]);
  const lsOutput = ls.ok ? ls.out.trim() : "";
  for (const fpath of splitlines(lsOutput)) {
    if (!fpath || !isRuleFile(fpath)) continue;
    const show = git(["show", `${baseBranch}:${prefix}${fpath}`]);
    if (!show.ok) continue;
    addRules(set, parseRulesFromText(show.out));
  }
  return set;
}

/** Read all rule files from the current working tree. */
export function getCurrentRules(): RuleSet {
  const set = emptySet();
  for (const pattern of RULE_GLOBS) {
    for (const fpath of pySorted(pyGlob(RULES_DIR, pattern, true))) addRules(set, parseRulesFromText(readText(fpath)));
  }
  return set;
}

interface Change {
  action: string;
  number: Py;
  name: Py;
  hash: unknown;
  reason?: Py;
  fields?: string[];
}

const strip = (v: Py): Py => {
  if (typeof v !== "string") throw new TypeError(`'${typeof v}' object has no attribute 'strip'`);
  // str.strip(): Python whitespace.
  return v.replace(new RegExp(`^${PY_SPACE}+|${PY_SPACE}+$`, "gu"), "");
};

function changedFields(base: Rule, curr: Rule): string[] {
  const changes: string[] = [];
  if (!pyEq(strip(pyGet(base, "description", "")), strip(pyGet(curr, "description", "")))) changes.push("description");
  if (!pyEq(pyGet(base, "links"), pyGet(curr, "links"))) changes.push("links");
  if (!pyEq(pyGet(base, "name"), pyGet(curr, "name"))) changes.push("name");
  if (!pyEq(pyGet(base, "type"), pyGet(curr, "type"))) changes.push("type");
  return changes;
}

/** Compute the diff between base and current rule sets. */
export function diffRules(base: RuleSet, current: RuleSet) {
  const hashRepairs = new Map<unknown, [unknown, unknown]>();
  for (const [num, baseHash] of base.numbers) {
    const currHash = current.numbers.get(num);
    if (!pyTruthy(currHash as Py) || pyEq(currHash, baseHash)) continue;
    const baseRule = base.byNumber.get(num);
    const currRule = current.byNumber.get(num);
    if (!baseRule || !currRule) continue;
    // Allow corrective hash changes for the same semantic rule identity.
    if (
      pyEq(pyGet(baseRule, "number"), pyGet(currRule, "number")) &&
      pyEq(pyGet(baseRule, "name"), pyGet(currRule, "name")) &&
      pyEq(pyGet(baseRule, "type"), pyGet(currRule, "type"))
    ) {
      hashRepairs.set(num, [baseHash, currHash]);
    }
  }

  const addedHashes = new Set([...current.rules.keys()].filter((h) => !base.rules.has(h)));
  const removedHashes = new Set([...base.rules.keys()].filter((h) => !current.rules.has(h)));
  const commonHashes = [...base.rules.keys()].filter((h) => current.rules.has(h));
  for (const [oldHash, newHash] of hashRepairs.values()) {
    addedHashes.delete(newHash);
    removedHashes.delete(oldHash);
  }

  const entry = (action: string, h: unknown, rule: Rule): Change => ({
    action,
    number: pyGet(rule, "number"),
    name: pyGet(rule, "name"),
    hash: h,
  });
  const added = pySorted(addedHashes, (h) => pyGet(current.rules.get(h)!, "number", "")).map((h) =>
    entry("added", h, current.rules.get(h)!),
  );
  const removed = pySorted(removedHashes, (h) => pyGet(base.rules.get(h)!, "number", "")).map((h) =>
    entry("removed", h, base.rules.get(h)!),
  );

  const modified: Change[] = [];
  const newlyDeprecated: Change[] = [];
  for (const h of pySorted(commonHashes, (h) => pyGet(current.rules.get(h)!, "number", ""))) {
    const b = base.rules.get(h)!;
    const c = current.rules.get(h)!;
    // Check for newly deprecated
    if (pyTruthy(pyGet(c, "deprecated")) && !pyTruthy(pyGet(b, "deprecated"))) {
      newlyDeprecated.push({ ...entry("deprecated", h, c), reason: pyGet(c, "deprecated_reason", "") });
      continue;
    }
    // Check for description or link changes
    const changes = changedFields(b, c);
    if (changes.length) modified.push({ ...entry("modified", h, c), fields: changes });
  }

  for (const [num, [, newHash]] of pySorted(hashRepairs, (kv) => kv[0])) {
    const b = base.byNumber.get(num)!;
    const c = current.byNumber.get(num)!;
    modified.push({ ...entry("modified", newHash, c), fields: ["hash", ...changedFields(b, c)] });
  }

  // Check for number reuse (append-only invariant)
  const reused: { number: unknown; old_hash: unknown; new_hash: unknown }[] = [];
  for (const [num, currHash] of current.numbers) {
    if (hashRepairs.has(num)) continue;
    if (base.numbers.has(num) && !pyEq(base.numbers.get(num), currHash)) {
      reused.push({ number: num, old_hash: base.numbers.get(num), new_hash: currHash });
    }
  }
  return { added, removed, modified, newlyDeprecated, reused };
}

/** Read changelog.yaml and return the next version number. */
export function nextVersion(changelogPath: string): number {
  if (!fs.existsSync(changelogPath)) return 1;
  const data = safeLoad(readText(changelogPath));
  if (!pyTruthy(data) || !(data instanceof Map && data.has("entries"))) return 1;
  const versions = pyList(pyGet(data, "entries")).map((e) => pyGet(e, "version", 0));
  if (!versions.length) return 1;
  let max = versions[0];
  for (const v of versions) if (Number(v) > Number(max)) max = v;
  return Number(max) + 1;
}

/** Build a human-readable summary line. */
export function formatSummary(added: unknown[], removed: unknown[], modified: unknown[], deprecated: unknown[]): string {
  const parts: string[] = [];
  if (added.length) parts.push(`${added.length} added`);
  if (removed.length) parts.push(`${removed.length} removed`);
  if (modified.length) parts.push(`${modified.length} modified`);
  if (deprecated.length) parts.push(`${deprecated.length} deprecated`);
  return parts.length ? parts.join(", ") : "no changes";
}

/** The local date, as str(date.today()). */
function today(): string {
  const d = new Date();
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

/**
 * One entry as PyYAML's dump(default_flow_style=False, sort_keys=False) writes it inside `entries:`: block style,
 * a sequence at its parent's indent, and a string quoted only when it would read back as another type.
 */
export function dumpEntry(entry: Record<string, unknown>): string {
  // PyYAML folds a string with a space once its line passes 80 columns, and this emitter folds elsewhere.
  // An entry holds rule numbers and short summaries, so a string that long is refused, not written differently.
  const check = (v: unknown): void => {
    if (typeof v === "string" && /\s/.test(v) && v.length + 8 > 80) {
      throw new Error(`changelog entry string too long to write as PyYAML does: ${v}`);
    }
    if (Array.isArray(v)) v.forEach(check);
    else if (v && typeof v === "object") Object.values(v).forEach(check);
  };
  check(entry);
  const doc = new Document([entry], {
    schema: "failsafe",
    version: "1.1",
    // The same implicit types the loader resolves, so a string that would read back as a date is quoted.
    customTags: CUSTOM_TAGS_FOR_DUMP as never,
  });
  return doc.toString({ indentSeq: false, singleQuote: true, lineWidth: 80, minContentWidth: 0 });
}

// Strings PyYAML quotes because they would resolve to another type (resolver.py).
const CUSTOM_TAGS_FOR_DUMP = [
  /^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF)$/,
  /^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$/,
  /^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$/,
  /^(?:~|null|Null|NULL|)$/,
  /^(?:[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]|[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$/,
  /^=$/,
  /^<<$/,
].map((test, i) => ({
  tag: `tag:yaml.org,2002:implicit-${i}`,
  default: true,
  test,
  resolve: (s: string) => s,
  // Never chosen to write a value: these only make a string that would read back as another type quoted.
  identify: () => false,
}));
// The one non-string value an entry holds: its version, an int.
CUSTOM_TAGS_FOR_DUMP.push({
  tag: "tag:yaml.org,2002:int",
  default: true,
  // Plain scalars are never parsed here, and an int pattern above already quotes int-like strings.
  test: /(?!)/,
  resolve: (s: string) => s,
  identify: (v: unknown) => typeof v === "number" && Number.isInteger(v),
  stringify: ({ value }: { value: unknown }) => String(value),
} as never);

/** Append the entry to the changelog text, as PyYAML's dump of the whole file would write it. */
export function appendEntry(existing: string | null, entry: Record<string, unknown>): string {
  const item = dumpEntry(entry);
  if (existing === null) return "entries:\n" + item;
  const data = safeLoad(existing);
  if (!pyTruthy(data) || !(data instanceof Map && data.has("entries"))) return "entries:\n" + item;
  const keys = [...data.keys()];
  if (keys[keys.length - 1] !== "entries" || !Array.isArray(data.get("entries")) || !/^entries:\n/m.test(existing)) {
    throw new Error(`${CHANGELOG_PATH}: 'entries' is not the last top-level key, so an entry cannot be appended`);
  }
  if (!(data.get("entries") as Py[]).length) {
    // PyYAML writes an empty list in flow style: `entries: []`.
    return existing.replace(/^entries: \[\]\n?$/m, "entries:\n") + item;
  }
  return (existing.endsWith("\n") ? existing : existing + "\n") + item;
}

export function main(argv: string[]): number {
  const baseBranch = argv.length > 0 ? argv[0] : "main";
  console.log(`Diffing rules against '${baseBranch}'...`);
  const base = getBaseRules(baseBranch);
  const current = getCurrentRules();
  if (!base.rules.size) console.log(`No rules found in '${baseBranch}'. This may be the initial import.`);

  const { added, removed, modified, newlyDeprecated, reused } = diffRules(base, current);

  // Report number reuse violations
  if (reused.length) {
    console.log("\n!!! NUMBER REUSE DETECTED !!!");
    console.log("The following rule numbers were reused with different hashes.");
    console.log("This violates the append-only numbering invariant.\n");
    for (const r of reused) console.log(`  ${pyStr(r.number)}: was ${pyStr(r.old_hash)}, now ${pyStr(r.new_hash)}`);
    console.log(`\n${reused.length} number(s) reused. Fix before merging.`);
    return 1;
  }

  // Print summary
  const summary = formatSummary(added, removed, modified, newlyDeprecated);
  console.log(`\nChanges: ${summary}`);
  console.log(`  Base rules:    ${base.rules.size}`);
  console.log(`  Current rules: ${current.rules.size}`);
  if (added.length) {
    console.log(`\n  Added (${added.length}):`);
    for (const a of added) console.log(`    + ${pyStr(a.number)} (${pyStr(a.name)})`);
  }
  if (removed.length) {
    console.log(`\n  Removed (${removed.length}):`);
    for (const r of removed) console.log(`    - ${pyStr(r.number)} (${pyStr(r.name)})`);
  }
  if (newlyDeprecated.length) {
    console.log(`\n  Deprecated (${newlyDeprecated.length}):`);
    for (const d of newlyDeprecated) {
      const reason = pyTruthy(d.reason!) ? ` — ${pyStr(d.reason)}` : "";
      console.log(`    ~ ${pyStr(d.number)} (${pyStr(d.name)})${reason}`);
    }
  }
  if (modified.length) {
    console.log(`\n  Modified (${modified.length}):`);
    for (const m of modified) console.log(`    * ${pyStr(m.number)} (${pyStr(m.name)}) [${m.fields!.join(", ")}]`);
  }
  if (!added.length && !removed.length && !modified.length && !newlyDeprecated.length) {
    console.log("\nNo rule changes detected.");
    return 0;
  }

  // Build changelog entry
  const version = nextVersion(CHANGELOG_PATH);
  const changes: Record<string, unknown>[] = [];
  const group = (action: string, list: Change[], verb: string) => {
    if (list.length) changes.push({ action, summary: `${list.length} rules ${verb}`, rules: list.map((c) => c.number) });
  };
  group("added", added, "added");
  group("removed", removed, "removed");
  group("modified", modified, "modified");
  group("deprecated", newlyDeprecated, "deprecated");
  const entry = { version, date: today(), changes };

  // Append to changelog
  const existing = fs.existsSync(CHANGELOG_PATH) ? readText(CHANGELOG_PATH) : null;
  fs.writeFileSync(CHANGELOG_PATH, appendEntry(existing, entry));
  console.log(`\nChangelog entry v${version} appended to ${CHANGELOG_PATH}`);
  return 0;
}

if (import.meta.main) {
  process.exitCode = main(process.argv.slice(2));
}
