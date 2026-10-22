/**
 * The server's command line: `--help` answers without polling or listening,
 * and a path the dashboard cannot serve stops it before it listens.
 *
 *   bun test examples/dashboard
 */
import { expect, test, describe, afterAll } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SERVER = join(import.meta.dir, "server.ts");
const scratch = mkdtempSync(join(Bun.env.HOME ? join(Bun.env.HOME, "tmp") : tmpdir(), "dashboard-test-"));
afterAll(() => rmSync(scratch, { recursive: true, force: true }));

function runServer(...args: string[]) {
  // A port nothing listens on, so a server that wrongly gets past startup
  // is caught by the timeout rather than by a clash.
  const proc = Bun.spawnSync(["bun", SERVER, ...args], {
    env: { ...Bun.env, PORT: "1", HOST: "127.0.0.1" },
    stdout: "pipe",
    stderr: "pipe",
    timeout: 20_000,
  });
  return { code: proc.exitCode, out: proc.stdout.toString(), err: proc.stderr.toString() };
}

describe("--help", () => {
  for (const flag of ["--help", "-h"]) {
    test(`${flag} prints usage and exits 0`, () => {
      const { code, out } = runServer(flag);
      expect(code).toBe(0);
      expect(out).toContain("Usage: bun examples/dashboard/server.ts");
      expect(out).toContain("FORGECTL_BIN");
      expect(out).toContain("/healthz");
      expect(out).toContain("server.ts ~/src/a ~/src/b");
      expect(out).toContain("DASHBOARD_REPOS=~/src/a:~/src/b");
    });
  }

  test("wins over a path that could not be served", () => {
    const { code, out } = runServer(join(scratch, "missing"), "--help");
    expect(code).toBe(0);
    expect(out).toContain("Usage:");
  });
});

describe("a path with no forgectl project", () => {
  test("a missing directory exits 1 and names it", () => {
    const missing = join(scratch, "missing");
    const { code, err } = runServer(missing);
    expect(code).toBe(1);
    expect(err).toContain(`error: ${missing}: no such directory`);
  });

  test("a directory with no plan exits 1 with forgectl's reason", () => {
    const empty = join(scratch, "empty");
    Bun.spawnSync(["mkdir", "-p", empty]);
    const { code, err } = runServer(empty);
    expect(code).toBe(1);
    expect(err).toContain(`error: ${empty}: no forgectl plan here (no-database)`);
  });

  test("one bad path among good ones still refuses to start", () => {
    const empty = join(scratch, "empty2");
    Bun.spawnSync(["mkdir", "-p", empty]);
    const { code, err } = runServer(join(import.meta.dir, "..", ".."), empty);
    expect(code).toBe(1);
    expect(err).toContain(`error: ${empty}:`);
  });
});
