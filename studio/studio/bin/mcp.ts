// studio/bin/mcp.ts — `bun run studio/bin/mcp.ts` : the MCP profile server entrypoint.
//
// STUDIO TOOLING (issue #25; docs/protocol.md §8.5, §13). Spawned by the studio (or a
// test) as a stdio subprocess: it binds ONE in-process hub session and serves the MCP
// profile (rung-3/4 read resources + emit-spec/apply-action/observe tools) over
// newline-delimited JSON-RPC 2.0 on stdin/stdout. It is loopback/stdio only (§8.4) — no
// network is opened.
//
// Trust boundary (OQ3): the studio injects the per-session operator token via the
// `SF_MCP_OPERATOR_TOKEN` env var (held in-process, presented ONCE at the authority-
// gated join, NEVER a tool-call argument). The session is gated by `SF_MCP_GATING_TOKEN`
// (the studio's registerToken). A server spawned WITHOUT the matching operator token on
// a gated session is downgraded to `watch` at join and every write tool is denied (C6).
//
// Keyless posture (Decision 7): this entrypoint reads NO provider API key. The only
// secret it consumes is the per-session capability token above — not a model key.
//
// stdout is RESERVED for JSON-RPC frames; all diagnostics go to stderr.

import { fileURLToPath } from 'node:url';
import { join, isAbsolute, resolve } from 'node:path';

import { SessionHub } from '../../server/hub';
import { createStudioExt } from '../server-ext';
import { McpProfileServer, serveStdio } from '../mcp-server';
// chord-runtime-js/ stays JS (no build step) — keep the .js extension on this import.
import * as registry from '../../chord-runtime-js/registry.js';

// Repo root: studio/bin/ -> ../../ is the repo root.
const REPO_ROOT = fileURLToPath(new URL('../../', import.meta.url));

function env(name: string, fallback = ''): string {
  const v = process.env[name];
  return v == null || v === '' ? fallback : v;
}

function main(): void {
  const sessionId = env('SF_MCP_SESSION', 's1');
  const seed = env('SF_MCP_SEED', 'baseline');
  const actor = env('SF_MCP_ACTOR', `mcp-${sessionId}`);
  const role = env('SF_MCP_ROLE', 'operator');
  const projectArg = env('SF_MCP_PROJECT', 'examples/markdown-editor');
  const projectDir = isAbsolute(projectArg) ? projectArg : resolve(REPO_ROOT, projectArg);
  const fixturesDir = join(projectDir, 'tests', 'fixtures');
  const schemaPath = join(REPO_ROOT, 'chord-runtime-js', 'schema.json');

  // The token the STUDIO gated this session with (registerToken) — makes the session
  // tokened so a privileged join must authenticate (§8.3).
  const gatingToken = env('SF_MCP_GATING_TOKEN');
  // The operator token the studio INJECTED into THIS process (held in-process, presented
  // at join only). Absent => an unauthorized server: it will be downgraded to watch.
  const operatorToken = env('SF_MCP_OPERATOR_TOKEN') || null;

  // Build the in-process framework hub + studio extension and seed the bound session
  // BEFORE serving, so the authority gate is armed before the first request (§10).
  const hub = new SessionHub({ fixturesDir });
  const studio = createStudioExt(hub);
  hub.use(studio);
  // Create + seed the session, then arm its token gate (the studio's per-session secret).
  hub.getOrCreate(sessionId, seed);
  if (gatingToken) studio.registerToken(sessionId, gatingToken);

  const server = new McpProfileServer({
    hub,
    studio,
    session: sessionId,
    seed,
    actor,
    role,
    token: operatorToken,
    schemaPath,
    registry,
  });

  process.stderr.write(
    `[mcp] serving session '${sessionId}' (seed '${seed}', role '${role}', ` +
      `${gatingToken ? 'gated' : 'un-gated'}, ${operatorToken ? 'token-injected' : 'no-token'}) ` +
      `over stdio JSON-RPC.\n`,
  );

  serveStdio(server, process.stdin, process.stdout);
  process.stdin.resume();
}

main();
