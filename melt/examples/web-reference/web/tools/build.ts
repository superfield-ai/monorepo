// The build command: the only way the release artifact is made. It bundles the UI, adds the Melt browser
// telemetry module, adds subresource integrity to both entry pages, publishes the CSP hash of every inline
// script, and proves no test code reached the output. On any failure it leaves no output directory behind.
import { readdir, rm } from "node:fs/promises";
import { basename, dirname, join, relative, resolve } from "node:path";
import { checkBundle } from "./bundleCheck.ts";

export interface BuildOptions {
  /** The web project root, holding src/index.html and src/signin.html. */
  root: string;
  /** Output directory. Removed first, and removed again if the build fails. */
  outdir: string;
  /** The Melt browser telemetry module (melt/crates/melt-telemetry/assets/melt-telemetry.js). */
  telemetry: string;
}

export interface BuiltFile {
  name: string;
  bytes: number;
  gzipBytes: number;
}

export interface BuildResult {
  files: BuiltFile[];
  /** CSP source expressions for the entry pages' inline scripts. There are none unless a page adds one. */
  inlineScriptHashes: string[];
}

const ENTRY_PAGES = ["index.html", "signin.html"];

export async function buildArtifact(options: BuildOptions): Promise<BuildResult> {
  await rm(options.outdir, { recursive: true, force: true });
  try {
    return await buildInto(options);
  } catch (error) {
    await rm(options.outdir, { recursive: true, force: true });
    throw error;
  }
}

/**
 * One Alpine, and it is the CSP build. The Chord client imports "alpinejs", the standard build, which compiles
 * directive expressions with `new Function` and so needs `unsafe-eval`. Both names resolve to the CSP build's
 * ES module, so the page holds one Alpine and the policy needs no `unsafe-eval`.
 */
const useCspAlpine: Bun.BunPlugin = {
  name: "alpine-csp",
  setup(build) {
    build.onResolve({ filter: /^(alpinejs|@alpinejs\/csp)$/ }, () => ({
      path: join(dirname(require.resolve("@alpinejs/csp")), "module.esm.js"),
    }));
  },
};

async function buildInto({ root, outdir, telemetry }: BuildOptions): Promise<BuildResult> {
  let result: Awaited<ReturnType<typeof Bun.build>>;
  try {
    result = await Bun.build({
      entrypoints: ENTRY_PAGES.map((page) => join(root, "src", page)),
      outdir,
      minify: true,
      splitting: true,
      metafile: true,
      plugins: [useCspAlpine],
      naming: { entry: "[name]-[hash].[ext]", chunk: "[name]-[hash].[ext]", asset: "[name]-[hash].[ext]" },
    });
  } catch (error) {
    const reasons = error instanceof AggregateError ? error.errors : [error];
    throw new Error(`bundling failed:\n${reasons.map((r) => String(r instanceof Error ? r.message : r)).join("\n")}`);
  }
  if (!result.success) throw new Error(`bundling failed:\n${result.logs.map(String).join("\n")}`);

  // The entry pages keep their names: the host serves them by name, and everything they load by hash.
  for (const output of result.outputs) {
    if (output.kind !== "entry-point" || !output.path.endsWith(".html")) continue;
    const name = basename(output.path).replace(/-[a-z0-9]+\.html$/, ".html");
    await Bun.write(join(outdir, name), await Bun.file(output.path).text());
    if (resolve(output.path) !== resolve(join(outdir, name))) await rm(output.path);
  }
  for (const page of ENTRY_PAGES) {
    if (!(await Bun.file(join(outdir, page)).exists())) throw new Error(`the bundler did not produce ${page}`);
  }
  await dropEmptyScript(join(outdir, "signin.html"), outdir);

  // The telemetry module is a hashed asset like the rest. The index page loads it first, so its fetch wrapper is
  // in place before the app's first API call.
  const telemetryBytes = new Uint8Array(await Bun.file(telemetry).arrayBuffer());
  const telemetryName = `melt-telemetry-${new Bun.CryptoHasher("sha256").update(telemetryBytes).digest("hex").slice(0, 8)}.js`;
  await Bun.write(join(outdir, telemetryName), telemetryBytes);
  const indexPath = join(outdir, "index.html");
  let index = await Bun.file(indexPath).text();
  const firstScript = index.indexOf('<script type="module"');
  if (firstScript < 0) throw new Error("the index page loads no module to put the telemetry module before");
  index = `${index.slice(0, firstScript)}<script type="module" src="./${telemetryName}"></script>${index.slice(firstScript)}`;

  // A chunk the app loads later, with `import()`, is fetched with no integrity hash unless the page names it. Name
  // each one in a modulepreload link that carries the hash, and the browser checks the chunk against it.
  const chunks = result.outputs.filter((o) => o.kind === "chunk").map((o) => basename(o.path)).sort();
  const preloads = chunks
    .map((name) => `<link rel="modulepreload" crossorigin href="./${name}">`)
    .join("");
  index = index.replace("</head>", `${preloads}</head>`);

  // No test code reached the artifact.
  await checkBundle({ root, outdir, inputs: Object.keys(result.metafile?.inputs ?? {}) });

  // Subresource integrity on every script and stylesheet the entry pages reference.
  index = await addIntegrity(index, outdir);
  await Bun.write(indexPath, index);
  const signinPath = join(outdir, "signin.html");
  await Bun.write(signinPath, await addIntegrity(await Bun.file(signinPath).text(), outdir));

  // The CSP hash of every inline script, for the host's policy.
  const inlineScriptHashes: string[] = [];
  for (const page of ENTRY_PAGES) {
    const html = await Bun.file(join(outdir, page)).text();
    for (const match of html.matchAll(/<script>([\s\S]*?)<\/script>/g)) {
      inlineScriptHashes.push(`'sha256-${digest("sha256", match[1]!)}'`);
    }
  }
  await Bun.write(join(outdir, "csp.json"), `${JSON.stringify({ "script-src": inlineScriptHashes }, null, 2)}\n`);

  const files: BuiltFile[] = [];
  for (const name of (await readdir(outdir)).sort()) {
    const bytes = new Uint8Array(await Bun.file(join(outdir, name)).arrayBuffer());
    files.push({ name, bytes: bytes.byteLength, gzipBytes: Bun.gzipSync(bytes).byteLength });
  }
  return { files, inlineScriptHashes };
}

/** The sign-in page needs no script. The bundler gives it an empty one anyway, so remove it. */
async function dropEmptyScript(page: string, outdir: string): Promise<void> {
  const html = await Bun.file(page).text();
  const tag = /<script\b[^>]*\bsrc="?\.\/([^"\s>]+)"?[^>]*><\/script>/.exec(html);
  if (!tag) return;
  const file = Bun.file(join(outdir, tag[1]!));
  if ((await file.arrayBuffer()).byteLength > 0) throw new Error(`the sign-in page loads a script that is not empty: ${tag[1]}`);
  await rm(join(outdir, tag[1]!));
  await Bun.write(page, html.replace(tag[0], ""));
}

/** Adds `integrity` to `<script src>`, `<link rel="stylesheet" href>` and `<link rel="modulepreload" href>` tags that reference a local file. */
async function addIntegrity(html: string, outdir: string): Promise<string> {
  let out = html;
  for (const [tag, kind] of html.matchAll(/<(script|link)\b[^>]*>/g)) {
    if (kind === "link" && !/\brel="?(stylesheet|modulepreload)"?/.test(tag)) continue;
    const ref = /\b(?:src|href)=(?:"([^"]+)"|([^\s>]+))/.exec(tag);
    const target = ref?.[1] ?? ref?.[2];
    if (!target || /^[a-z]+:/i.test(target) || target.startsWith("//")) continue;
    if (/\bintegrity=/.test(tag)) continue;
    const file = Bun.file(join(outdir, target.replace(/^\.?\//, "")));
    if (!(await file.exists())) throw new Error(`entry page references ${target}, which the build did not produce`);
    const hash = digest("sha384", new Uint8Array(await file.arrayBuffer()));
    out = out.replace(tag, tag.replace(/>$/, ` integrity="sha384-${hash}">`));
  }
  return out;
}

function digest(algorithm: "sha256" | "sha384", data: string | Uint8Array): string {
  return new Bun.CryptoHasher(algorithm).update(data).digest("base64");
}

if (import.meta.main) {
  const root = resolve(import.meta.dir, "..");
  const outdir = process.env.WEB_REFERENCE_OUT ? resolve(process.env.WEB_REFERENCE_OUT) : join(root, "dist");
  const telemetry = resolve(root, "../../../crates/melt-telemetry/assets/melt-telemetry.js");
  try {
    const { files } = await buildArtifact({ root, outdir, telemetry });
    for (const { name, bytes, gzipBytes } of files) {
      console.log(`  ${relative(root, join(outdir, name)).padEnd(40)} ${String(bytes).padStart(8)} B  ${String(gzipBytes).padStart(7)} B gzip`);
    }
  } catch (error) {
    console.error(`build failed: ${error instanceof Error ? error.message : String(error)}`);
    process.exit(1);
  }
}
