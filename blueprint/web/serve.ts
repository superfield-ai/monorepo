#!/usr/bin/env -S bun --no-install
// Calypso dev server.
//   / -> web/index.html
//   /* -> files under blueprint/ (files only, no directories, no path traversal)
//
//     bun web/serve.ts [PORT]
//
// PORT 0, the default, picks a free port. Only GET is served; any other method answers 501, as the
// retired serve.py's http.server did. Bun resolves `.` and `..` segments before a request reaches handle(),
// so `/../x` is served as `/x` where serve.py answered 403 (docs/decisions.md).
import * as dgram from "node:dgram";
import * as dns from "node:dns/promises";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

export const REPO = fs.realpathSync(path.join(import.meta.dir, ".."));

const MIME: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".yaml": "text/yaml; charset=utf-8",
  ".yml": "text/yaml; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
};

/** Best-effort: the IP used to reach external networks. */
async function localIp(): Promise<string> {
  try {
    return await new Promise<string>((resolve, reject) => {
      const s = dgram.createSocket("udp4");
      s.on("error", reject);
      s.connect(80, "8.8.8.8", () => {
        const address = s.address().address;
        s.close();
        resolve(address);
      });
    });
  } catch {
    return (await dns.lookup(os.hostname(), { family: 4 })).address;
  }
}

function err(code: number, msg: string): Response {
  return new Response(msg, { status: code, headers: { "Content-Type": "text/plain" } });
}

/** urllib.parse.unquote: %XX escapes as UTF-8, with invalid sequences replaced. */
function unquote(s: string): string {
  return s.replace(/(?:%[0-9a-fA-F]{2})+/g, (run) => {
    const bytes = new Uint8Array(run.length / 3);
    for (let i = 0; i < bytes.length; i++) bytes[i] = parseInt(run.slice(i * 3 + 1, i * 3 + 3), 16);
    return new TextDecoder("utf-8").decode(bytes);
  });
}

/** Answer one GET for a request target (path and query). */
export function handle(target: string): Response {
  let raw = unquote(target.split("?")[0]);
  // Root -> index
  if (raw === "/" || raw === "") raw = "/web/index.html";
  let candidate = path.resolve(REPO, raw.replace(/^\/+/, ""));
  try {
    candidate = fs.realpathSync(candidate);
  } catch {
    // A path that does not exist is checked in its lexical form.
  }
  // Reject path traversal
  if (!candidate.startsWith(REPO + path.sep)) return err(403, "Forbidden");
  let stat: fs.Stats;
  try {
    stat = fs.statSync(candidate);
  } catch {
    return err(404, "Not Found");
  }
  if (stat.isDirectory()) return err(403, "Directory listing not allowed");
  const ct = MIME[path.extname(candidate).toLowerCase()] ?? "application/octet-stream";
  let body: Buffer;
  try {
    body = fs.readFileSync(candidate);
  } catch {
    return err(500, "Read error");
  }
  return new Response(body, {
    status: 200,
    headers: { "Content-Type": ct, "Content-Length": String(body.length), "Cache-Control": "no-store" },
  });
}

/** Start the server. Logs every answer that is not 2xx. */
export function serve(port: number) {
  return Bun.serve({
    hostname: "0.0.0.0",
    port,
    fetch(req) {
      const url = new URL(req.url);
      const target = url.pathname + url.search;
      const res = req.method === "GET" ? handle(target) : err(501, `Unsupported method ('${req.method}')`);
      if (!String(res.status).startsWith("2")) console.log(`  ${req.method} ${target} HTTP/1.1  [${res.status}]`);
      return res;
    },
  });
}

if (import.meta.main) {
  const arg = process.argv[2];
  if (arg !== undefined && !/^\s*[-+]?\d+\s*$/.test(arg)) {
    console.error(`ValueError: invalid literal for int() with base 10: '${arg}'`);
    process.exit(1);
  }
  const ip = await localIp();
  const server = serve(arg === undefined ? 0 : parseInt(arg, 10));
  console.log();
  console.log("  Calypso State Machine Visualizer");
  console.log("  " + "─".repeat(33));
  console.log(`  http://localhost:${server.port}/`);
  console.log(`  http://${ip}:${server.port}/`);
  console.log();
  console.log("  Ctrl+C to stop");
  console.log();
  process.on("SIGINT", () => {
    console.log("\n  Stopped.");
    server.stop(true);
    process.exit(0);
  });
}
