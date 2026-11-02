// The bundle check: proves no test code reached the release artifact. It runs inside the build and on its own.
// Test code lives outside this project, in the Rust tests that drive the built artifact in a real browser. The
// check is a proof anyway: it fails on any input that comes from a tests folder and on any output that carries a
// string only test code holds.
import { readdir } from "node:fs/promises";
import { join, relative, resolve } from "node:path";

/** Strings that exist only in test code. Any of them in the artifact fails the check. */
export const FORBIDDEN_IN_ARTIFACT = ["bun:bundle", "bun:test", "__melt_test_harness__", "__MELT_TEST__"];

export interface CheckOptions {
  root: string;
  outdir: string;
  /** The bundler's input list. Empty when the check runs on its own, against the output only. */
  inputs: string[];
}

export async function checkBundle({ root, outdir, inputs }: CheckOptions): Promise<void> {
  const fromTests = inputs
    .map((input) => relative(root, resolve(root, input)))
    .filter((input) => /(^|\/)(tests?|__tests__)\//.test(input) || /\.(test|spec)\.[tj]sx?$/.test(input));
  if (fromTests.length > 0) throw new Error(`test code reached the artifact: ${fromTests.join(", ")}`);

  for (const name of (await readdir(outdir)).sort()) {
    const text = await Bun.file(join(outdir, name)).text();
    const found = FORBIDDEN_IN_ARTIFACT.filter((marker) => text.includes(marker));
    if (found.length > 0) {
      throw new Error(`test code reached the artifact: ${name} contains ${found.map((m) => JSON.stringify(m)).join(", ")}`);
    }
  }
}

if (import.meta.main) {
  const root = resolve(import.meta.dir, "..");
  const outdir = process.argv[2] ? resolve(process.argv[2]) : join(root, "dist");
  try {
    await checkBundle({ root, outdir, inputs: [] });
    console.log(`bundle check passed: ${outdir}`);
  } catch (error) {
    console.error(`bundle check failed: ${error instanceof Error ? error.message : String(error)}`);
    process.exit(1);
  }
}
