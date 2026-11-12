// test/chord-server-rs-conformance.test.ts
//
// THE gate proving chord-server-rs's axum + tokio-tungstenite `/ws` server
// (issue #72) is graded conformant by the SAME Vamp conformance runner used
// against the TypeScript servers — over a REAL compiled Rust binary, driven
// end-to-end through vamp/conformance-runner.ts's `--endpoint` seam and the
// built-in vamp/clients/ws-endpoint-client.ts (issue #72's WS client).
//
// This is the cross-language milestone (chord/REFACTOR-PLAN.md Phase 5): an
// independent-language implementation passes the SAME conformance suite over
// the wire at verdict level, sharing zero code with this TS/JS tree (enforced
// separately by chord-server-rs/tests/no_shared_code.rs).
//
// Boots the compiled `chord-server-rs` binary as a REAL subprocess (never an
// in-process shortcut), captures its machine-readable boot line for the
// OS-assigned ephemeral port, probes /healthz, then:
//   1. runs the runner against the frozen verdict-level vector profile
//      (chord/conformance/vectors/verdict/) and asserts exit 0 + ok +
//      vectorsExecuted > 0.
//   2. runs the SAME runner against a directory with one deliberately
//      broken vector (a fault-injected wrong expected verdict) and asserts a
//      non-zero exit with reason `graded-failure` — proving the grading is
//      real: zero-vectors/no-op greens are impossible.
//
// LOUD-FAIL (test-coverage policy invariant #1): if the compiled binary is
// missing or never boots, this test FAILS loudly with build instructions —
// it never skips silently.

import { spawn, type ChildProcessByStdio } from 'node:child_process';
import type { Readable } from 'node:stream';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import { runCli } from '../vamp/conformance-runner';

const REPO_ROOT = fileURLToPath(new URL('../', import.meta.url));
const VERDICT_VECTORS_DIR = join(REPO_ROOT, 'chord/conformance/vectors/verdict');

/** Resolve the compiled binary. `CHORD_SERVER_RS_BIN` overrides for CI/local
 * flexibility; otherwise prefer a release build, falling back to debug. */
function resolveBinary(): string {
  const candidates = [
    process.env.CHORD_SERVER_RS_BIN,
    // The monorepo's one Cargo workspace builds into target/cli at the repository root.
    join(REPO_ROOT, '..', 'target', 'cli', 'release', 'chord-server'),
    join(REPO_ROOT, '..', 'target', 'cli', 'debug', 'chord-server'),
    join(REPO_ROOT, 'chord-server-rs', 'target', 'release', 'chord-server'),
    join(REPO_ROOT, 'chord-server-rs', 'target', 'debug', 'chord-server'),
  ].filter((p): p is string => !!p);
  const found = candidates.find((p) => existsSync(p));
  if (!found) {
    throw new Error(
      `chord-server-rs binary not found (checked: ${candidates.join(', ')}). Build it first: ` +
        'cargo build -p chord-server-rs --bin chord-server',
    );
  }
  return found;
}

async function waitForHealthz(url: string, timeoutMs = 10000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  let lastErr: unknown;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`${url}/healthz`);
      if (res.status === 200) return;
    } catch (err) {
      lastErr = err;
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`chord-server-rs /healthz never returned 200 within ${timeoutMs}ms (last error: ${lastErr})`);
}

/** Spawn the binary and resolve once it prints its machine-readable boot
 * line (`{"url":...,"port":...}`) — the FIRST stdout line (src/bin/chord-server.rs). */
function bootChordServerRs(bin: string, keyFile: string): Promise<{ child: ChildProcessByStdio<null, Readable, Readable>; url: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(bin, [], {
      // The server binds only a ticket's role (chord/frames.md §4.1.1). The ws-endpoint client mints its
      // driving join's ticket from the same key file.
      env: { PORT: '0', SF_HOST: '127.0.0.1', PATH: process.env.PATH ?? '', CHORD_JOIN_TICKET_KEY_FILE: keyFile },
      stdio: ['ignore', 'pipe', 'pipe'],
    }) as ChildProcessByStdio<null, Readable, Readable>;

    let buf = '';
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error(`chord-server-rs did not print a boot line within 10s (stdout so far: ${buf})`));
    }, 10000);
    const onExit = (code: number | null) => {
      cleanup();
      reject(new Error(`chord-server-rs exited early with code ${code}`));
    };
    function cleanup() {
      clearTimeout(timer);
      child.stdout.removeListener('data', onData);
      child.removeListener('exit', onExit);
    }
    function onData(chunk: string) {
      buf += chunk;
      const nl = buf.indexOf('\n');
      if (nl < 0) return;
      const line = buf.slice(0, nl);
      cleanup();
      try {
        const parsed = JSON.parse(line);
        resolve({ child, url: parsed.url });
      } catch (err) {
        reject(new Error(`chord-server-rs boot line was not JSON: ${line} (${err})`));
      }
    }
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', onData);
    child.on('exit', onExit);
  });
}

describe('chord-server-rs conformance — the built-in WS client over a REAL compiled binary (#72)', () => {
  let child: ChildProcessByStdio<null, Readable, Readable>;
  let httpUrl: string;
  let wsUrl: string;

  let keyDir: string;

  beforeAll(async () => {
    const bin = resolveBinary();
    keyDir = mkdtempSync(join(tmpdir(), 'chord-ticket-key-'));
    const keyFile = join(keyDir, 'key');
    writeFileSync(keyFile, 'chord-server-rs-conformance-ticket-key-0123456789', { mode: 0o600 });
    process.env.CHORD_JOIN_TICKET_KEY_FILE = keyFile;
    const booted = await bootChordServerRs(bin, keyFile);
    child = booted.child;
    httpUrl = booted.url;
    wsUrl = `${httpUrl.replace(/^http/, 'ws')}/ws`;
    await waitForHealthz(httpUrl);
  }, 20000);

  afterAll(() => {
    child?.kill();
    delete process.env.CHORD_JOIN_TICKET_KEY_FILE;
    if (keyDir) rmSync(keyDir, { recursive: true, force: true });
  });

  it('probes /healthz for HTTP 200', async () => {
    const res = await fetch(`${httpUrl}/healthz`);
    expect(res.status).toBe(200);
  });

  it('grades the flagship verdict vectors over the wire: exit 0, ok, vectorsExecuted > 0', async () => {
    const { code, report } = await runCli(['--vectors', VERDICT_VECTORS_DIR, '--endpoint', wsUrl], {
      log: () => {},
      out: () => {},
    });
    expect(
      report.ok,
      `failed vectors: ${JSON.stringify(report.vectors.filter((v) => !v.pass))} reason=${report.reason}`,
    ).toBe(true);
    expect(report.vectorsExecuted).toBeGreaterThan(0);
    expect(code).toBe(0);
  });

  // AC2: a deliberately-broken vector (fault-injected wrong expected verdict)
  // makes the SAME run exit non-zero — proving grading is real, not a
  // structural no-op green.
  it('a deliberately-broken vector makes the SAME run exit non-zero (graded-failure)', async () => {
    const brokenDir = mkdtempSync(join(tmpdir(), 'chord-server-rs-broken-vector-'));
    try {
      const spec = JSON.parse(readFileSync(join(VERDICT_VECTORS_DIR, 'accept.json'), 'utf8'));
      writeFileSync(join(brokenDir, 'accept.json'), JSON.stringify(spec));
      // `accept.json` genuinely validates to `accept`; pin the WRONG expected
      // verdict so a passing engine is graded as a failure — proof the
      // comparison actually runs.
      writeFileSync(
        join(brokenDir, 'accept.expected.json'),
        JSON.stringify({ verdict: 'reject', diagnosticKinds: ['schema'] }),
      );
      const { code, report } = await runCli(['--vectors', brokenDir, '--endpoint', wsUrl], {
        log: () => {},
        out: () => {},
      });
      expect(code).toBe(1);
      expect(report.ok).toBe(false);
      expect(report.reason).toBe('graded-failure');
    } finally {
      rmSync(brokenDir, { recursive: true, force: true });
    }
  });
});
