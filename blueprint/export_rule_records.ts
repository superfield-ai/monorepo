#!/usr/bin/env -S bun --no-install
// Export canonical rule records and a reproducible source manifest.
//
//     bun export_rule_records.ts OUTPUT_DIR
//
// Writes OUTPUT_DIR/rules.jsonl and OUTPUT_DIR/manifest.json from rules/ beside this script. Both files are
// the retired export_rule_records.py's byte for byte, so the corpus and records digests do not move.
// A file that is not a rule document, a malformed rule, or a duplicate rule ID or hash exits 1.
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import { parseArgs } from "node:util";
import { pyCompare, pyJson, pyJoin, pyStr, sortPathParts } from "./tooling/py.ts";
import { safeLoad, type Py } from "./tooling/pyyaml.ts";

const NON_RULE_YAML = new Set<string>();
const REQUIRED_FIELDS = ["number", "hash", "name", "type", "description", "deprecated"];

export class ExportError extends Error {
  override name = "ValueError";
}

function sha256(data: Uint8Array | string): string {
  return createHash("sha256").update(data).digest("hex");
}

export interface Manifest {
  schema_version: number;
  corpus_sha256: string;
  records_sha256: string;
  record_count: number;
  rule_types: Map<unknown, number>;
  source_files: { path: string; sha256: string; rule_count: number }[];
  skipped_files: string[];
}

/** Export the rules under repoRoot/rules to outputDir. */
export function exportRecords(outputDir: string, repoRoot: string = import.meta.dir): Manifest {
  const rulesRoot = pyJoin(repoRoot, "rules");
  // pathlib's glob, which also matches names that start with a dot, sorted part by part as pathlib sorts.
  const glob = (dir: string, pattern: string) =>
    [...new Bun.Glob(pattern).scanSync({ cwd: dir, dot: true, followSymlinks: true, onlyFiles: false })].map((r) =>
      pyJoin(dir, r),
    );
  const exists = (d: string) => fs.existsSync(d);
  let paths = exists(`${rulesRoot}/blueprints`) ? sortPathParts(glob(`${rulesRoot}/blueprints`, "*.yaml")) : [];
  paths = paths.concat(
    exists(`${rulesRoot}/implementations`) ? sortPathParts(glob(`${rulesRoot}/implementations`, "**/*.yaml")) : [],
  );
  if (!paths.length) throw new ExportError(`No rule YAML found under ${rulesRoot}`);

  const records: Map<string, Py>[] = [];
  const sourceFiles: Manifest["source_files"] = [];
  const skippedFiles: string[] = [];
  const seenIds = new Set<unknown>();
  const seenHashes = new Set<unknown>();
  const typeCounts = new Map<unknown, number>();
  const corpus = createHash("sha256");
  const decoder = new TextDecoder("utf-8", { fatal: true });

  for (const file of paths) {
    const relative = path.relative(repoRoot, file);
    if (NON_RULE_YAML.has(relative)) {
      skippedFiles.push(relative);
      continue;
    }
    const content = fs.readFileSync(file);
    const data = safeLoad(decoder.decode(content));
    const meta = data instanceof Map ? data.get("meta") : undefined;
    const rules = data instanceof Map ? data.get("rules") : undefined;
    if (!(data instanceof Map) || !(meta instanceof Map) || !Array.isArray(rules)) {
      throw new ExportError(`${relative} is not a rule document`);
    }
    const domain = meta.get("domain");
    if (typeof domain !== "string" || !domain) throw new ExportError(`${relative} has no domain`);

    const fileHash = sha256(content);
    corpus.update(Buffer.from(relative, "utf8"));
    corpus.update(Buffer.from([0]));
    corpus.update(content);
    corpus.update(Buffer.from([0]));
    sourceFiles.push({ path: relative, sha256: fileHash, rule_count: rules.length });

    for (const rule of rules) {
      if (!(rule instanceof Map) || REQUIRED_FIELDS.some((k) => !rule.has(k))) {
        throw new ExportError(`${relative} contains a malformed rule`);
      }
      const ruleId = rule.get("number");
      const ruleHash = rule.get("hash");
      if (seenIds.has(ruleId) || seenHashes.has(ruleHash)) {
        throw new ExportError(`Duplicate rule ID or hash in ${relative}: ${pyStr(ruleId)}`);
      }
      seenIds.add(ruleId);
      seenHashes.add(ruleHash);
      typeCounts.set(rule.get("type"), (typeCounts.get(rule.get("type")) ?? 0) + 1);
      const details = new Map<unknown, Py>();
      for (const [k, v] of rule) if (!REQUIRED_FIELDS.includes(k as string)) details.set(k, v);
      records.push(
        new Map<string, Py>([
          ["schema_version", 1],
          ["rule_id", ruleId!],
          ["rule_hash", ruleHash!],
          ["domain", domain],
          ["name", rule.get("name")!],
          ["type", rule.get("type")!],
          ["description", rule.get("description")!],
          ["links", rule.has("links") ? rule.get("links")! : []],
          ["deprecated", rule.get("deprecated")!],
          ["details", details],
          ["source", new Map([["path", relative], ["sha256", fileHash]])],
        ]),
      );
    }
  }

  const recordBytes = Buffer.from(
    records.map((r) => pyJson(r, { ensureAscii: false, sortKeys: true }) + "\n").join(""),
    "utf8",
  );
  const manifest: Manifest = {
    schema_version: 1,
    corpus_sha256: corpus.digest("hex"),
    records_sha256: sha256(recordBytes),
    record_count: records.length,
    rule_types: new Map([...typeCounts].sort((a, b) => pyCompare(a, b))),
    source_files: sourceFiles,
    skipped_files: skippedFiles,
  };
  fs.mkdirSync(outputDir, { recursive: true });
  fs.writeFileSync(path.join(outputDir, "rules.jsonl"), recordBytes);
  fs.writeFileSync(
    path.join(outputDir, "manifest.json"),
    pyJson(manifest, { ensureAscii: false, indent: 2, sortKeys: true }) + "\n",
  );
  return manifest;
}

/** str(pathlib.Path(p)): no empty or "." parts and no trailing slash. */
function pathStr(p: string): string {
  const abs = p.startsWith("/");
  const lead = p.startsWith("//") && !p.startsWith("///") ? "//" : abs ? "/" : "";
  const parts = p.split("/").filter((x) => x !== "" && x !== ".");
  return lead + parts.join("/") || ".";
}

const USAGE = "usage: export_rule_records.ts [-h] output_dir";
const HELP = `${USAGE}

Export canonical rule records and a reproducible source manifest.

positional arguments:
  output_dir  Directory for rules.jsonl and manifest.json

options:
  -h, --help  show this help message and exit`;

export function main(argv: string[]): number {
  let args;
  try {
    args = parseArgs({ args: argv, allowPositionals: true, options: { help: { type: "boolean", short: "h" } } });
  } catch (e) {
    console.error(`${USAGE}\nexport_rule_records.ts: error: ${(e as Error).message}`);
    return 2;
  }
  if (args.values.help) {
    console.log(HELP);
    return 0;
  }
  if (args.positionals.length !== 1) {
    const why = args.positionals.length ? `unrecognized arguments: ${args.positionals.slice(1).join(" ")}` : "the following arguments are required: output_dir";
    console.error(`${USAGE}\nexport_rule_records.ts: error: ${why}`);
    return 2;
  }
  const outputDir = pathStr(args.positionals[0]);
  let manifest: Manifest;
  try {
    manifest = exportRecords(outputDir);
  } catch (e) {
    if (!(e instanceof ExportError)) throw e;
    console.error(`ValueError: ${e.message}`);
    return 1;
  }
  console.log(`Exported ${manifest.record_count} rules to ${outputDir}`);
  console.log(`Corpus SHA-256: ${manifest.corpus_sha256}`);
  return 0;
}

if (import.meta.main) {
  process.exitCode = main(process.argv.slice(2));
}
