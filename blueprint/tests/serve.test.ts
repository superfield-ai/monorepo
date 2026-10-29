// Tests for web/serve.ts: the files it serves and the requests it refuses.
import { afterAll, describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as net from "node:net";
import * as path from "node:path";
import { handle, REPO, serve } from "../web/serve.ts";

const server = serve(0);
afterAll(() => server.stop(true));

/** One raw HTTP/1.1 request, so the request target reaches the server as written. */
function raw(method: string, target: string): Promise<{ status: number; head: string; body: string }> {
  return new Promise((resolve, reject) => {
    const sock = net.connect(server.port!, "127.0.0.1", () => {
      sock.write(`${method} ${target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`);
    });
    let data = "";
    sock.on("data", (d) => (data += d.toString()));
    sock.on("end", () => {
      const [head, ...body] = data.split("\r\n\r\n");
      resolve({ status: Number(head.split(" ")[1]), head, body: body.join("\r\n\r\n") });
    });
    sock.on("error", reject);
  });
}

describe("web server", () => {
  test("/ serves web/index.html", async () => {
    const r = await raw("GET", "/");
    expect(r.status).toBe(200);
    expect(r.head).toContain("text/html; charset=utf-8");
    expect(r.head.toLowerCase()).toContain("cache-control: no-store");
    expect(r.body).toBe(fs.readFileSync(path.join(REPO, "web", "index.html"), "utf8"));
  });

  test("a YAML file under blueprint/ is served with its type", async () => {
    const r = await raw("GET", "/retired_terms.yaml?x=1");
    expect(r.status).toBe(200);
    expect(r.head).toContain("text/yaml; charset=utf-8");
  });

  test("a missing file is 404 and a directory is 403", async () => {
    expect((await raw("GET", "/nope.txt")).status).toBe(404);
    const dir = await raw("GET", "/rules");
    expect(dir.status).toBe(403);
    expect(dir.body).toBe("Directory listing not allowed");
  });

  test("an encoded path traversal is 403", async () => {
    const r = await raw("GET", "/web%2f..%2f..%2f..%2fetc%2fpasswd");
    expect(r.status).toBe(403);
    expect(r.body).toBe("Forbidden");
    expect(handle("/../../etc/passwd").status).toBe(403);
  });

  test("a method other than GET is 501", async () => {
    expect((await raw("POST", "/")).status).toBe(501);
  });
});
