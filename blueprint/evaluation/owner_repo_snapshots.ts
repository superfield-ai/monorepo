#!/usr/bin/env -S bun --no-install
// Materialize the owner-repos-1 sources as evaluation scenarios: one `OUT/<source>/snapshot/rules` per source of
// tests/fixtures/owner-repos-sources.json, read with `git archive COMMIT:PATH` from the owner's repository.
//
//     bun evaluation/owner_repo_snapshots.ts --repo MONOREPO_ROOT --out DIR [--sources FILE]
//
// The output is the --scenarios directory of evaluate_baselines.ts for tests/fixtures/reviewed-owner-repos.json,
// and the trees Platform audits (platform/tests/hosted_owner_repos_dataset.rs). Every commit is in this monorepo's
// history: Blueprint's own repository joined it with its history on 23 October 2026. A shallow clone lacks them,
// and the run then fails naming the commit. It prints `{source: tree_sha}` of each snapshot's rules tree as JSON.
//
// Exit status: 0 when every source was written, 2 for bad arguments or a commit or path the repository lacks.
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { parseArgs } from "node:util";

const HERE = import.meta.dir;
export const SOURCES = path.join(HERE, "..", "tests", "fixtures", "owner-repos-sources.json");

export interface Source {
  repository: string;
  commit: string;
  path: string;
  split: string;
}

export function loadSources(file: string = SOURCES): Record<string, Source> {
  const doc = JSON.parse(fs.readFileSync(file, "utf8"));
  if (doc.format !== "owner-repo-sources/1") throw new Error(`${file}: format ${doc.format}`);
  return doc.sources;
}

function git(repo: string, args: string[]): Buffer {
  const r = spawnSync("git", ["-C", repo, ...args], { maxBuffer: 256 * 1024 * 1024 });
  if (r.status !== 0) throw new Error(`git ${args.join(" ")}: ${r.stderr?.toString().trim()}`);
  return r.stdout;
}

/** Write every source's rules tree under `out` and answer each tree's git object ID. */
export function materialize(repo: string, out: string, sources: Record<string, Source>): Record<string, string> {
  const trees: Record<string, string> = {};
  for (const name of Object.keys(sources).sort()) {
    const s = sources[name];
    const spec = `${s.commit}:${s.path}`;
    trees[name] = git(repo, ["rev-parse", "--verify", spec]).toString().trim();
    const kind = git(repo, ["cat-file", "-t", trees[name]]).toString().trim();
    if (kind !== "tree") throw new Error(`${spec} is a ${kind}, not a tree`);
    const dest = path.join(out, name, "snapshot", "rules");
    fs.rmSync(path.join(out, name), { recursive: true, force: true });
    fs.mkdirSync(dest, { recursive: true });
    const tar = git(repo, ["archive", "--format=tar", spec]);
    const x = spawnSync("tar", ["-x", "-C", dest], { input: tar });
    if (x.status !== 0) throw new Error(`tar for ${name}: ${x.stderr?.toString().trim()}`);
  }
  return trees;
}

if (import.meta.main) {
  const { values } = parseArgs({ options: { repo: { type: "string" }, out: { type: "string" }, sources: { type: "string" } } });
  if (!values.repo || !values.out) {
    console.error("usage: owner_repo_snapshots.ts --repo MONOREPO_ROOT --out DIR [--sources FILE]");
    process.exit(2);
  }
  try {
    console.log(JSON.stringify(materialize(values.repo, values.out, loadSources(values.sources ?? SOURCES)), null, 2));
  } catch (e) {
    console.error(String(e instanceof Error ? e.message : e));
    process.exit(2);
  }
}
