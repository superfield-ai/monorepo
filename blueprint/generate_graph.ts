#!/usr/bin/env -S bun --no-install
// Generate rules/graph.yaml from all rule YAML files.
//
//     bun generate_graph.ts
//
// Writes rules/graph.yaml beside this script, in the layout the retired generate_graph.py wrote.
import * as fs from "node:fs";
import * as path from "node:path";
import { pyGet, pyGlob, pyJoin, pyList, pyOr, pySorted, pyStr, pyTruthy, readText, relpath } from "./tooling/py.ts";
import { safeLoad, type Py } from "./tooling/pyyaml.ts";

/** The graph of the rules under `rulesDir`, as the text of graph.yaml. */
export function renderGraph(rulesDir: string): { text: string; nodes: number; edges: number } {
  // Collect all rule files
  const blueprintFiles = pySorted(pyGlob(rulesDir, "blueprints/*.yaml"));
  const implFiles = pySorted(pyGlob(rulesDir, "implementations/**/*.yaml", true));
  const allFiles = [...blueprintFiles, ...implFiles];

  const nodes = new Map<unknown, Py[]>(); // hash -> [number, name, type, domain, relative_path]
  let edges: Py[][] = []; // [source_hash, rel, target_hash]
  const filesMap = new Map<string, string>(); // key -> relative path

  for (const fpath of allFiles) {
    const data = safeLoad(readText(fpath));
    const meta = pyGet(data, "meta", new Map());
    const domain = pyGet(meta, "domain", "");

    // Determine relative path without extension
    const relPath = relpath(fpath, rulesDir);
    const relPathNoExt = splitext(relPath);

    // Build files map key. The test reads the whole path, as the Python tool did.
    const basename = splitext(path.basename(fpath));
    const filesKey = fpath.includes("implementations")
      ? `IMPL-${basename.replaceAll("-ts", "").toUpperCase()}` // e.g. arch-ts -> IMPL-ARCH
      : basename.toUpperCase();
    filesMap.set(filesKey, `rules/${relPath}`);

    for (const rule of pyList(pyGet(data, "rules", []))) {
      const h = pyGet(rule, "hash");
      if (!pyTruthy(h)) continue;
      nodes.set(h, [pyGet(rule, "number", ""), pyGet(rule, "name", ""), pyGet(rule, "type", ""), domain, relPathNoExt]);
      for (const link of pyList(pyOr(pyGet(rule, "links", []), []))) {
        if (link instanceof Map) {
          const target = pyGet(link, "target");
          const rel = pyGet(link, "rel");
          if (pyTruthy(target) && pyTruthy(rel)) edges.push([h, rel, target]);
        }
      }
    }
  }

  // Filter edges to only valid hashes
  edges = edges.filter((e) => nodes.has(e[0]) && nodes.has(e[2]));

  const lines: string[] = [];
  lines.push("corpus_version: 1\n");
  lines.push("generated: '2026-03-14T00:00:00Z'\n");
  lines.push(`rule_count: ${nodes.size}\n`);
  lines.push("nodes:\n");
  for (const [h, v] of nodes) lines.push(`  ${pyStr(h)}: [${v.map(pyStr).join(", ")}]\n`);
  lines.push("edges:\n");
  for (const e of edges) lines.push(`- [${e.map(pyStr).join(", ")}]\n`);
  lines.push("files: {");
  lines.push([...filesMap].map(([k, v]) => `${k}: ${v}`).join(", "));
  lines.push("}\n");
  return { text: lines.join(""), nodes: nodes.size, edges: edges.length };
}

/** os.path.splitext(p)[0]. */
function splitext(p: string): string {
  const slash = p.lastIndexOf("/");
  const dot = p.lastIndexOf(".");
  if (dot <= slash + 1) return p;
  // A leading run of dots in the name is not an extension.
  if (/^\.+$/.test(p.slice(slash + 1, dot))) return p;
  return p.slice(0, dot);
}

if (import.meta.main) {
  const rulesDir = pyJoin(import.meta.dir, "rules");
  const graph = renderGraph(rulesDir);
  fs.writeFileSync(`${rulesDir}/graph.yaml`, graph.text);
  console.log(`Generated graph.yaml with ${graph.nodes} nodes and ${graph.edges} edges.`);
}
