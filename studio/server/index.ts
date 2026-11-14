// server/index.ts
//
// Boots the authoritative shared-state service (protocol §8):
//   1. A static file server for the no-build browser runtime. It serves
//      /chord-client-js and /node_modules with correct MIME types, and crucially an
//      ES-module content-type (text/javascript) for .js so the browser can
//      `import "alpinejs"` etc. via the import map declared in
//      chord-client-js/index.html. The active project's fixtures are served under
//      /fixtures (architecture §1.1, C16).
//   2. A WebSocket endpoint (ws) on the SAME port, reached by HTTP `upgrade` at
//      path `/ws`. Every WS connection is a session actor; ops are routed to the
//      authoritative `SessionHub` (server/session.ts) which broadcasts state.
//
// The server is bootable PROGRAMMATICALLY: `start({ port })` resolves to
// `{ url, port, host, hub, close }` so the harness/eval and tests can bring it up
// on an ephemeral port (port 0). It also runs directly under bun (bun server/index.ts).
//
// Constraints self-verified here:
//   C5  the spec is never executed: WS frames are JSON.parse'd into data and handed
//       to the hub; static serving never runs spec content. Static paths are
//       sandboxed to the allowed roots (and /fixtures to the project fixtures dir)
//       with traversal rejected.
//   C6  authority lives in the hub/Session, not in any served asset.

import http from 'node:http';
import { readFile, stat } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { WebSocketServer } from 'ws';

import { SessionHub } from './hub';
import { containedPath, sanitizeRelative } from './path-contain';

const PROJECT_ROOT = fileURLToPath(new URL('..', import.meta.url));

// Default active project (architecture §1.1): the flagship Markdown editor. Its
// tests/fixtures/ dir holds baseline.json / seed.json / nav-surface.json.
const DEFAULT_PROJECT_DIR = path.join(PROJECT_ROOT, 'examples', 'markdown-editor');

// Only these top-level directories are ever served as static roots (architecture §1.1).
// The active project's fixtures are served separately under /fixtures.
// `chord-client-js` is the Phase-4 Alpine reference client (chord/REFACTOR-PLAN.md) —
// the served reference client now that the Lit `fabric/` client is retired (#74).
// `chord-runtime-js` is the fabric-independent shared home (dev-scout #70, relocated
// by #74) for the four framework-neutral modules (store/validator/registry/compat) —
// a served root so chord-client-js/runtime.js's `../chord-runtime-js/*.js` relative
// import resolves in the browser.
const STATIC_ROOTS = ['chord', 'chord-client-js', 'chord-runtime-js', 'node_modules'];

// Extension -> Content-Type. .js MUST be an ES-module-loadable type so the
// import map in chord-client-js/index.html resolves bare specifiers in the browser.
const MIME: Record<string, string> = {
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.cjs': 'text/javascript; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.map': 'application/json; charset=utf-8',
  '.html': 'text/html; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.ico': 'image/x-icon',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.gif': 'image/gif',
  '.webp': 'image/webp',
  '.woff': 'font/woff',
  '.woff2': 'font/woff2',
  '.ttf': 'font/ttf',
  '.txt': 'text/plain; charset=utf-8',
  '.wasm': 'application/wasm',
};

function contentType(filePath: string): string {
  return MIME[path.extname(filePath).toLowerCase()] || 'application/octet-stream';
}

/**
 * Resolve a request pathname to an absolute file inside one of the allowed roots,
 * or null if it escapes the sandbox / targets a disallowed root (C5 traversal guard).
 * Containment + the realpath symlink defense live in the shared `containedPath` helper
 * (server/path-contain.ts) so every route enforces the same (strongest) protection.
 */
function resolveStaticPath(pathname: string): string | null {
  let decoded: string;
  try {
    decoded = decodeURIComponent(pathname);
  } catch {
    return null;
  }
  // The top-level directory must be an allowed static root before we resolve further.
  const rel = sanitizeRelative(decoded);
  if (!rel) return null;
  const top = rel.split(/[/\\]/)[0];
  if (!STATIC_ROOTS.includes(top)) return null;
  return containedPath(PROJECT_ROOT, rel);
}

/**
 * Resolve a `/fixtures/<file>` request to an absolute file inside the active
 * project's fixtures dir, or null if it escapes the sandbox (C5 traversal guard).
 * Only files under `fixturesDir` are reachable; `..` and symlink escapes are rejected
 * by the shared `containedPath` helper.
 */
function resolveFixturePath(pathname: string, fixturesDir: string): string | null {
  const prefix = '/fixtures/';
  if (!pathname.startsWith(prefix)) return null;
  let decoded: string;
  try {
    decoded = decodeURIComponent(pathname.slice(prefix.length));
  } catch {
    return null;
  }
  return containedPath(fixturesDir, decoded);
}

/**
 * An extra static mount the caller asks the server to serve: every request under
 * `prefix` resolves to a file inside `dir` (protocol §13). This is a GENERIC
 * capability — the framework server has no knowledge of *what* is mounted; the
 * studio tooling (studio/bin/studio.ts) uses it to serve its own `studio/web/`
 * shell at `/studio/` without the framework core ever referencing the studio (C17).
 */
export interface StaticMount {
  prefix: string;
  dir: string;
}

/**
 * Resolve a request to a file inside a mounted `dir` whose URL prefix matches, or
 * null if the path does not match the mount / escapes the sandbox (C5 traversal
 * guard). Same containment rule as the /fixtures route.
 */
function resolveMountPath(pathname: string, mount: StaticMount): string | null {
  const prefix = mount.prefix.endsWith('/') ? mount.prefix : `${mount.prefix}/`;
  if (!pathname.startsWith(prefix)) return null;
  let decoded: string;
  try {
    decoded = decodeURIComponent(pathname.slice(prefix.length));
  } catch {
    return null;
  }
  return containedPath(mount.dir, decoded);
}

/** Stream one resolved regular file with the right MIME (shared by both routes). */
// dev-scout #31 seam (Service-Worker scope/serving, #28 / C11): RESOLVED decision
// (see examples/operator-console/SEAMS.md, mirrored on issue #28): #28 serves
// `sw.js` from the site ROOT via a dedicated route so it gets default root scope
// and can control /chord-client-js, /fixtures, and /node_modules WITHOUT a
// `Service-Worker-Allowed` header and WITHOUT widening the STATIC_ROOTS traversal
// guards above — the root route reads one known file, no path-traversal surface.
// serveFile (and its `Cache-Control: no-cache`) stays unchanged; this comment
// reserves the seam.
async function serveFile(req: http.IncomingMessage, res: http.ServerResponse, abs: string): Promise<void> {
  try {
    const info = await stat(abs);
    // Only regular files are served (directories are not listed/served).
    if (!info.isFile()) {
      res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8' });
      res.end('Forbidden');
      return;
    }
    const headers: Record<string, string | number> = {
      'Content-Type': contentType(abs),
      'Content-Length': info.size,
      'Cache-Control': 'no-cache',
    };
    if (req.method === 'HEAD') {
      res.writeHead(200, headers);
      res.end();
      return;
    }
    const body = await readFile(abs);
    res.writeHead(200, headers);
    res.end(body);
  } catch (err: any) {
    if (err && err.code === 'ENOENT') {
      res.writeHead(404, { 'Content-Type': 'text/plain; charset=utf-8' });
      res.end('Not Found');
      return;
    }
    res.writeHead(500, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end('Internal Server Error');
  }
}

async function handleStatic(
  req: http.IncomingMessage,
  res: http.ServerResponse,
  fixturesDir: string,
  staticMounts: StaticMount[],
): Promise<void> {
  const { pathname } = new URL(req.url || '', 'http://localhost');

  if (req.method !== 'GET' && req.method !== 'HEAD') {
    res.writeHead(405, { Allow: 'GET, HEAD' });
    res.end('Method Not Allowed');
    return;
  }

  // Convenience routes.
  if (pathname === '/' || pathname === '') {
    res.writeHead(302, { Location: '/chord-client-js/index.html' });
    res.end();
    return;
  }
  if (pathname === '/healthz') {
    res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end('ok');
    return;
  }

  // The active project's fixtures (architecture §1.1, C16): served from fixturesDir with
  // the SAME MIME + sandbox/traversal guards as the static roots.
  if (pathname.startsWith('/fixtures/')) {
    const fabs = resolveFixturePath(pathname, fixturesDir);
    if (!fabs) {
      res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8' });
      res.end('Forbidden');
      return;
    }
    await serveFile(req, res, fabs);
    return;
  }

  // Caller-configured static mounts (protocol §13): e.g. the studio shell at
  // `/studio/`. Checked before the framework static roots so a mounted prefix that
  // is not a framework root (like `/studio/`) is reachable. The framework has no
  // studio-specific knowledge — it just serves whatever mounts it was handed (C17).
  for (const mount of staticMounts) {
    const mabs = resolveMountPath(pathname, mount);
    if (mabs) {
      await serveFile(req, res, mabs);
      return;
    }
  }

  const abs = resolveStaticPath(pathname);
  if (!abs) {
    res.writeHead(403, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end('Forbidden');
    return;
  }
  await serveFile(req, res, abs);
}

/** Wrap a raw ws socket as a transport-agnostic client handle for the hub. */
function makeClient(ws: any) {
  return {
    actor: null as string | null,
    role: '',
    sessionId: null as string | null,
    session: null as any,
    send(obj: any) {
      if (ws.readyState === ws.OPEN) ws.send(JSON.stringify(obj));
    },
  };
}

export interface StartOpts {
  port?: number;
  host?: string;
  projectDir?: string;
  // Extra static mounts the server should serve (protocol §13). Generic: the
  // framework has no studio-specific code; the studio passes its own `web/` here.
  staticMounts?: StaticMount[];
  // Configure the hub AFTER it is created but BEFORE the socket starts listening.
  // This closes any unauthenticated window (§10): the studio composes its extension
  // and arms the per-session token/vouch here, so the auth gate is live before the
  // very first connection can be accepted. Generic — the framework calls it blindly.
  configure?: (hub: SessionHub) => void;
}

export interface Started {
  url: string;
  port: number;
  host: string;
  hub: SessionHub;
  close(): Promise<void>;
}

/**
 * True when an upgrade's `Origin` is absent (not a browser) or names the same host:port the
 * request was addressed to. An unparseable Origin, or an Origin with no Host, is refused.
 */
export function originMatchesHost(origin: string | undefined, host: string | undefined): boolean {
  if (origin === undefined) return true;
  if (!host) return false;
  try {
    return new URL(origin).host.toLowerCase() === host.toLowerCase();
  } catch {
    return false;
  }
}

/**
 * Boot the server.
 * @param opts port 0 => ephemeral. host '0.0.0.0' binds all interfaces (public
 *   dev-serving, C14). projectDir selects the active project (architecture §1.1); its
 *   tests/fixtures/ dir is served at /fixtures and is the source of baseline/seed.
 * @returns the bound url (loopback-normalized so local clients can navigate even
 *   when bound to 0.0.0.0/::), the real bound port, the hub, and close().
 */
export function start({
  port = 0,
  host = '127.0.0.1',
  projectDir = DEFAULT_PROJECT_DIR,
  staticMounts = [],
  configure,
}: StartOpts = {}): Promise<Started> {
  const fixturesDir = path.join(projectDir, 'tests', 'fixtures');
  const hub = new SessionHub({ fixturesDir });
  // Arm the hub (compose extensions, register tokens/vouches) BEFORE listening, so
  // there is no window where a connection is accepted with the auth gate disarmed (§10).
  configure?.(hub);
  const server = http.createServer((req, res) => {
    handleStatic(req, res, fixturesDir, staticMounts).catch(() => {
      if (!res.headersSent) res.writeHead(500);
      res.end();
    });
  });

  // Share the HTTP port with WS; only accept upgrades on /ws (protocol §8).
  // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: if the TypeScript server is kept, set `maxPayload`
  // (the same inbound frame cap as chord-server-rs) on this WebSocketServer (SUITE-6).
  const wss = new WebSocketServer({ noServer: true });
  server.on('upgrade', (req, socket, head) => {
    let pathname;
    try {
      pathname = new URL(req.url || '', 'http://localhost').pathname;
    } catch {
      socket.destroy();
      return;
    }
    if (pathname !== '/ws') {
      socket.destroy();
      return;
    }
    // Refuse a cross-origin upgrade (SUITE-3): a page on another origin must not drive this
    // socket with the visitor's browser. A browser always sends Origin; a non-browser client
    // sends none and is let through (it holds no ambient browser authority).
    if (!originMatchesHost(req.headers.origin, req.headers.host)) {
      socket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
      socket.destroy();
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => wss.emit('connection', ws, req));
  });

  wss.on('connection', (ws) => {
    const client = makeClient(ws);
    ws.on('message', (data: any) => {
      let msg;
      try {
        msg = JSON.parse(data.toString()); // C5: data only, never eval'd
      } catch {
        client.send({ t: 'error', reason: 'bad-json' });
        return;
      }
      hub.route(client, msg);
    });
    ws.on('close', () => hub.disconnect(client));
    ws.on('error', () => {
      /* close handler reaps the client */
    });
  });

  return new Promise<Started>((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, host, () => {
      server.removeListener('error', reject);
      const addr = server.address();
      const actualPort = typeof addr === 'object' && addr ? addr.port : port;
      // Loopback-normalize the advertised host: when bound to 0.0.0.0/:: (public
      // dev-serving), local clients (Playwright, the studio) must still navigate via
      // a loopback host. The real bound port is preserved.
      const urlHost = host === '0.0.0.0' || host === '::' ? '127.0.0.1' : host;
      const url = `http://${urlHost}:${actualPort}`;
      resolve({
        url,
        port: actualPort,
        host,
        hub,
        close() {
          return new Promise<void>((res) => {
            for (const ws of wss.clients) ws.terminate();
            wss.close(() => server.close(() => res()));
          });
        },
      });
    });
  });
}

// Standalone server entrypoint: `bun server/index.ts` (env: PORT, SF_HOST, SF_PROJECT).
if (import.meta.main) {
  const port = Number(process.env.PORT) || 4173;
  const host = process.env.SF_HOST || '127.0.0.1';
  const projectDir = process.env.SF_PROJECT
    ? path.resolve(process.env.SF_PROJECT)
    : undefined;
  start({ port, host, projectDir })
    .then(({ url }) => {
      // eslint-disable-next-line no-console
      console.log(`[superfield] server listening at ${url} (ws: ${url}/ws)`);
    })
    .catch((err) => {
      // eslint-disable-next-line no-console
      console.error('[superfield] failed to start:', err);
      process.exit(1);
    });
}
