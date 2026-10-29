// Shared test helpers: run a bun tool as a subprocess, and copy the tools into a scratch tree.
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { parseDocument } from "yaml";

export const REPO = path.resolve(import.meta.dir, "..");
export const FIXTURES = path.join(REPO, "tests", "fixtures");

/** The environment a tool runs in: `yaml` resolves from blueprint/node_modules, or from NODE_PATH in the CI image. */
export function toolEnv(extra: Record<string, string> = {}): Record<string, string> {
  const nodePath = [path.join(REPO, "node_modules"), process.env.NODE_PATH].filter(Boolean).join(path.delimiter);
  return { ...(process.env as Record<string, string>), NODE_PATH: nodePath, ...extra };
}

export interface Run {
  stdout: string;
  stderr: string;
  status: number;
}

export function runTool(script: string, args: string[] = [], cwd = REPO, env: Record<string, string> = {}): Run {
  const r = Bun.spawnSync([process.execPath, "--no-install", script, ...args], { cwd, env: toolEnv(env) });
  return { stdout: r.stdout.toString(), stderr: r.stderr.toString(), status: r.exitCode ?? -1 };
}

export function tempDir(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), "blueprint-test-"));
}

export function withTemp<T>(fn: (dir: string) => T): T {
  const dir = tempDir();
  try {
    return fn(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

/** Copy the bun tools, their library, and the terms file into dir, so a tool reads dir/rules as its own. */
export function copyTools(dir: string) {
  for (const f of fs.readdirSync(REPO)) {
    if (f.endsWith(".ts") || f === "retired_terms.yaml") fs.copyFileSync(path.join(REPO, f), path.join(dir, f));
  }
  fs.cpSync(path.join(REPO, "tooling"), path.join(dir, "tooling"), { recursive: true });
}

export function copyRules(dir: string, from = path.join(REPO, "rules")) {
  fs.cpSync(from, path.join(dir, "rules"), { recursive: true });
}

/** Set one field of one rule in a rule file, keeping the rest of the file as written. */
export function setRuleField(file: string, match: (rule: Map<string, unknown>) => boolean, field: string, value: (old: unknown) => unknown) {
  const doc = parseDocument(fs.readFileSync(file, "utf8"), { version: "1.1" });
  const rules = doc.toJS({ mapAsMap: true }).get("rules") as Map<string, unknown>[];
  rules.forEach((rule, i) => {
    if (match(rule)) doc.setIn(["rules", i, field], value(rule.get(field)));
  });
  fs.writeFileSync(file, doc.toString());
}

/** Write a rule file from plain objects. */
export function writeYaml(file: string, data: unknown) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const doc = parseDocument("{}");
  doc.contents = doc.createNode(data) as never;
  fs.writeFileSync(file, doc.toString());
}
