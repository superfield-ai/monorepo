// test/server.test.ts — authoritative shared-state service tests (protocol §8/§6).
//
// Real WebSocket clients against a real `start()` server on an ephemeral port. No
// browser. Proves the two load-bearing server invariants:
//   - a spec-op from actor A is broadcast as fresh state to actor B (this is what
//     makes A's generated surface appear for B);
//   - a role-denied op is rejected server-side (C6 — server is the sole authority).
//
// Loud-skip: there is no skip path. If the server cannot bind or the ws client
// cannot connect, these tests FAIL (not skip).
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { WebSocket } from 'ws';

import { start } from '../server/index';
import { readFile } from 'node:fs/promises';
import {
  mkdtempSync,
  mkdirSync,
  writeFileSync,
  symlinkSync,
  rmSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join as pathJoin } from 'node:path';

let server: any;
let wsBase: string;
let navSurface: any;
let baseline: any;

beforeAll(async () => {
  server = await start({ port: 0 });
  wsBase = server.url.replace(/^http/, 'ws') + '/ws';
  navSurface = JSON.parse(
    (await readFile(new URL('../examples/markdown-editor/tests/fixtures/nav-surface.json', import.meta.url))).toString(),
  );
  baseline = JSON.parse(
    (await readFile(new URL('../examples/markdown-editor/tests/fixtures/baseline.json', import.meta.url))).toString(),
  );
});

afterAll(async () => {
  if (server) await server.close();
});

/** Attempt an upgrade with an `Origin` header; resolves the HTTP status it was refused with, or 'open'. */
function upgradeWithOrigin(origin: string): Promise<number | 'open'> {
  return new Promise((resolve) => {
    const ws = new WebSocket(wsBase, { headers: { Origin: origin } });
    ws.on('open', () => {
      ws.close();
      resolve('open');
    });
    ws.on('unexpected-response', (_req: any, res: any) => resolve(res.statusCode));
    ws.on('error', () => resolve(0));
  });
}

describe('WebSocket upgrade Origin check (SUITE-3)', () => {
  it('an upgrade with a foreign Origin is refused', async () => {
    expect(await upgradeWithOrigin('http://evil.example')).toBe(403);
    expect(await upgradeWithOrigin('null')).toBe(403);
    expect(await upgradeWithOrigin('not a url')).toBe(403);
  });

  it('accepts this server\'s own origin and a client that sends no Origin', async () => {
    expect(await upgradeWithOrigin(wsBase.replace('ws://', 'http://').replace('/ws', ''))).toBe('open');
    const c = await open(); // no Origin header
    c.ws.close();
  });
});

/** Open a ws client that buffers every decoded frame in `client.frames`. */
function open(): Promise<any> {
  const ws = new WebSocket(wsBase);
  const frames: any[] = [];
  ws.on('message', (d: any) => {
    try {
      frames.push(JSON.parse(d.toString()));
    } catch {
      /* ignore non-JSON */
    }
  });
  const client = { ws, frames, send: (o: any) => ws.send(JSON.stringify(o)) };
  return new Promise((resolve, reject) => {
    ws.on('open', () => resolve(client));
    ws.on('error', reject);
  });
}

/** Poll a client's buffered frames until `pred` matches one (or time out -> fail). */
async function waitFrame(client: any, pred: (f: any) => boolean, { timeout = 5000, interval = 25 }: { timeout?: number; interval?: number } = {}) {
  const startT = Date.now();
  while (Date.now() - startT < timeout) {
    const hit = client.frames.find(pred);
    if (hit) return hit;
    await new Promise((r) => setTimeout(r, interval));
  }
  throw new Error('timed out waiting for frame; got: ' + JSON.stringify(client.frames.map((f: any) => f.t)));
}

describe('shared-state server', () => {
  it('broadcasts a full state frame to a client on join (with presence)', async () => {
    const a = await open();
    a.send({ t: 'join', session: 's-join', actor: 'A', role: 'editor' });
    const state = await waitFrame(a, (f) => f.t === 'state');
    expect(Array.isArray(state.documents)).toBe(true);
    expect(state.documents.length).toBeGreaterThan(0);
    expect(state.presence).toContain('A');
    expect(state.spec).toBeTruthy();
    a.ws.close();
  });

  it('an unseeded join still yields the baseline spec (Phase 1 non-breaking pin)', async () => {
    // The default path (no `seed` on the join frame) must be byte-identical to today:
    // the active spec deep-equals the served baseline fixture.
    const a = await open();
    a.send({ t: 'join', session: 's-default-seed', actor: 'A', role: 'editor' });
    const state = await waitFrame(a, (f) => f.t === 'state');
    expect(state.spec).toEqual(baseline);
    a.ws.close();
  });

  it("propagates A's spec-op to B as a fresh broadcast state (C5/C-collab)", async () => {
    const session = 's-prop';
    const a = await open();
    const b = await open();
    a.send({ t: 'join', session, actor: 'A', role: 'editor' });
    b.send({ t: 'join', session, actor: 'B', role: 'editor' });
    await waitFrame(a, (f) => f.t === 'state');
    await waitFrame(b, (f) => f.t === 'state');

    // A mutates the application itself: a distinctly-named spec so propagation is
    // unambiguous (B never sent this spec).
    const newSpec = { ...JSON.parse(JSON.stringify(navSurface)), name: 'propagated-app' };
    b.frames.length = 0; // ignore the join broadcasts; watch for the NEW state
    a.send({ t: 'spec-op', session, spec: newSpec });

    const bState = await waitFrame(b, (f) => f.t === 'state' && f.spec && f.spec.name === 'propagated-app');
    expect(bState.spec.name).toBe('propagated-app');
    // and the new surface really is the nav-surface (has an outline node somewhere)
    expect(JSON.stringify(bState.spec.surfaces)).toContain('"outline"');

    a.ws.close();
    b.ws.close();
  });

  it('rejects a role-denied op server-side (C6): a viewer cannot spec-op', async () => {
    const session = 's-deny';
    const v = await open();
    v.send({ t: 'join', session, actor: 'V', role: 'viewer' });
    await waitFrame(v, (f) => f.t === 'state');

    v.frames.length = 0;
    // viewer role on the baseline spec lacks the entity.save capability spec-op needs.
    v.send({ t: 'spec-op', session, spec: { ...JSON.parse(JSON.stringify(navSurface)), name: 'hijack' } });

    const denied = await waitFrame(v, (f) => f.t === 'denied');
    expect(denied.t).toBe('denied');
    expect(String(denied.reason)).toMatch(/viewer/);
    // and authority held: no state frame with the rejected spec was broadcast.
    expect(v.frames.find((f: any) => f.t === 'state' && f.spec && f.spec.name === 'hijack')).toBeUndefined();

    v.ws.close();
  });

  it('a spec-op cannot widen authorization (C6 / §5): editor-granted save does NOT let a viewer mutate', async () => {
    const session = 's-escalate';
    const e = await open(); // privileged actor (may spec-op)
    const v = await open(); // viewer — must stay unable to mutate
    e.send({ t: 'join', session, actor: 'E', role: 'editor' });
    v.send({ t: 'join', session, actor: 'V', role: 'viewer' });
    await waitFrame(e, (f) => f.t === 'state');
    await waitFrame(v, (f) => f.t === 'state');

    // The editor broadcasts a spec whose authz table GRANTS the viewer role the
    // privileged `entity.save` capability (the escalation the adversary described).
    // The server must adopt the spec for presentation but pin authority to baseline.
    const escalated = JSON.parse(JSON.stringify(navSurface));
    escalated.name = 'escalation-attempt';
    escalated.roles = {
      viewer: ['editor', 'docList', 'save', 'navigate'],
      editor: ['editor', 'docList', 'save', 'navigate'],
    };
    e.send({ t: 'spec-op', session, spec: escalated });
    // Confirm the spec really was adopted/broadcast (so the only thing being tested
    // is whether the widened authz takes effect — not whether the spec-op landed).
    const adopted = await waitFrame(v, (f) => f.t === 'state' && f.spec && f.spec.name === 'escalation-attempt');
    expect(adopted.spec.roles.viewer).toContain('save');

    // Now the viewer attempts a mutating op. Despite the active spec claiming the
    // viewer holds `save`, the server's PINNED baseline policy must still deny it.
    v.frames.length = 0;
    v.send({ t: 'doc-op', session, docId: 'd1', patch: { title: 'hijacked-by-viewer' } });
    const denied = await waitFrame(v, (f) => f.t === 'denied');
    expect(denied.op).toBe('doc-op');
    expect(String(denied.reason)).toMatch(/viewer/);
    // and the document was NOT mutated by the denied op (no broadcast applying it).
    expect(
      v.frames.find(
        (f: any) =>
          f.t === 'state' &&
          (f.documents || []).some((d: any) => d.id === 'd1' && d.title === 'hijacked-by-viewer'),
      ),
    ).toBeUndefined();

    // A viewer spec-op is likewise still denied (cannot re-escalate via the spec).
    v.frames.length = 0;
    v.send({ t: 'spec-op', session, spec: { ...escalated, name: 'viewer-rewrite' } });
    const denied2 = await waitFrame(v, (f) => f.t === 'denied');
    expect(denied2.op).toBe('spec-op');

    e.ws.close();
    v.ws.close();
  });

  it('serves the normative capability registry at GET /chord-runtime-js/capabilities.json (§7)', async () => {
    // The registry artifact is served over the SAME /chord-runtime-js static root as
    // schema.json, so an independent client in any language can GET it and parse
    // capability semantics with a plain JSON parser (no traversal guards touched).
    const res = await fetch(server.url + '/chord-runtime-js/capabilities.json');
    expect(res.status).toBe(200);
    expect(String(res.headers.get('content-type'))).toMatch(/application\/json/);
    const served = await res.json();

    // The served body JSON-parses to the on-disk registry artifact, byte-for-byte.
    const onDisk = JSON.parse(
      (await readFile(new URL('../chord-runtime-js/capabilities.json', import.meta.url))).toString(),
    );
    expect(served).toEqual(onDisk);
    expect(Array.isArray(served.capabilities)).toBe(true);
    expect(served.capabilities.length).toBeGreaterThan(0);
  });

  it('excludes watch-role clients from presence (C14)', async () => {
    const session = 's-presence-watch';
    const ed = await open();
    const w = await open();
    ed.send({ t: 'join', session, actor: 'ED', role: 'editor' });
    await waitFrame(ed, (f) => f.t === 'state');

    ed.frames.length = 0;
    w.send({ t: 'join', session, actor: 'WATCHER', role: 'watch' });
    // the editor gets a fresh state broadcast when the watcher joins; presence must
    // include the editor but NOT the observe-only watcher.
    const st = await waitFrame(ed, (f) => f.t === 'state');
    expect(st.presence).toContain('ED');
    expect(st.presence).not.toContain('WATCHER');

    ed.ws.close();
    w.ws.close();
  });
});

// ----------------------------------------------------------------------------
// /fixtures route — traversal + SYMLINK-escape containment (C5, issue #63). The
// /fixtures route serves a project's tests/fixtures dir; it now shares the single
// `containedPath` helper with the static roots, mounts, seed loader, and publish. A
// dedicated server booted on a TEMP project dir lets us plant a symlink escape (which
// would pollute the git-tracked example fixtures otherwise) and assert BOTH directions
// over real HTTP: a contained fixture is served, a `..` traversal and a symlink escape
// are refused. If the platform cannot make symlinks the setup FAILS loudly.
// ----------------------------------------------------------------------------
describe('/fixtures route — traversal + symlink-escape containment (C5, issue #63)', () => {
  let srv: any;
  let base: string;
  let projectDir: string;
  let secretDir: string;

  beforeAll(async () => {
    projectDir = mkdtempSync(pathJoin(tmpdir(), 'sf-proj-'));
    const fixturesDir = pathJoin(projectDir, 'tests', 'fixtures');
    mkdirSync(fixturesDir, { recursive: true });
    writeFileSync(
      pathJoin(fixturesDir, 'ok.json'),
      JSON.stringify({ name: 'contained-fixture' }),
    );
    // A secret OUTSIDE the project, and a symlink to it INSIDE the fixtures dir.
    secretDir = mkdtempSync(pathJoin(tmpdir(), 'sf-secret-'));
    writeFileSync(pathJoin(secretDir, 'secret.json'), 'TOPSECRET-OUTSIDE-FIXTURE');
    symlinkSync(
      pathJoin(secretDir, 'secret.json'),
      pathJoin(fixturesDir, 'escape.json'),
    );
    srv = await start({ port: 0, projectDir });
    base = srv.url;
  });

  afterAll(async () => {
    if (srv) await srv.close();
    rmSync(projectDir, { recursive: true, force: true });
    rmSync(secretDir, { recursive: true, force: true });
  });

  it('serves a real CONTAINED fixture in-root', async () => {
    const res = await fetch(`${base}/fixtures/ok.json`);
    expect(res.status).toBe(200);
    expect((await res.json()).name).toBe('contained-fixture');
  });

  it('REFUSES a ../ traversal out of the fixtures dir', async () => {
    // %2e%2e%2f = ../ — the escape is neutralized to a within-root miss, never the
    // project's own package.json / baseline outside the fixtures dir.
    const res = await fetch(`${base}/fixtures/%2e%2e%2f%2e%2e%2fpackage.json`);
    expect(res.status).not.toBe(200);
  });

  it('REFUSES a symlink whose target escapes the fixtures dir (load-bearing)', async () => {
    const res = await fetch(`${base}/fixtures/escape.json`);
    expect(res.status).not.toBe(200);
    expect(await res.text()).not.toContain('TOPSECRET-OUTSIDE-FIXTURE');
  });
});
