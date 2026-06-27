// test/server.test.ts — authoritative shared-state service tests (CONTRACTS §5/§6).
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

  it('relays a screencast frame to watch-role clients ONLY (C14)', async () => {
    const session = 's-frame';
    const e = await open();
    const w = await open();
    e.send({ t: 'join', session, actor: 'E', role: 'editor' });
    w.send({ t: 'join', session, actor: 'W', role: 'watch' });
    await waitFrame(e, (f) => f.t === 'state');
    await waitFrame(w, (f) => f.t === 'state');

    e.frames.length = 0;
    w.frames.length = 0;
    server.hub.broadcastFrame(session, 'data:image/jpeg;base64,AAAA');

    const wf = await waitFrame(w, (f) => f.t === 'frame');
    expect(wf.data).toBe('data:image/jpeg;base64,AAAA');
    // the editor must NEVER receive a frame (frames are watch-only)
    await new Promise((r) => setTimeout(r, 150));
    expect(e.frames.find((f: any) => f.t === 'frame')).toBeUndefined();

    e.ws.close();
    w.ws.close();
  });

  it('replays the last cached frame to a watcher that joins AFTER it (no broken image)', async () => {
    const session = 's-frame-replay';
    const e = await open();
    e.send({ t: 'join', session, actor: 'E', role: 'editor' });
    await waitFrame(e, (f) => f.t === 'state');

    // a frame is produced while NO watcher is connected (the common case: the studio
    // starts the screencast before a human opens the watch page).
    server.hub.broadcastFrame(session, 'data:image/jpeg;base64,BBBB');

    // a watcher joins later and must immediately receive the cached current frame.
    const w = await open();
    w.send({ t: 'join', session, actor: 'W2', role: 'watch' });
    const wf = await waitFrame(w, (f) => f.t === 'frame');
    expect(wf.data).toBe('data:image/jpeg;base64,BBBB');

    e.ws.close();
    w.ws.close();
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
// Phase 2 — the per-session authentication boundary (CONTRACTS §5/§6, the
// load-bearing security gate). On a TOKENED session a privileged (write/steer/
// publish) role claim must present a valid token (or be a server-vouched actor)
// or it is SILENTLY downgraded to `watch`; `watch`/`viewer` need no token; and a
// session with NO registered token behaves exactly as before (non-breaking).
//
// The token is the boundary, NOT the self-asserted join role: these tests pin
// that an `editor` claim is honored iff the connection authenticates. Real ws
// clients (which CAN carry a token, unlike the frozen browser runtime) drive it.
const TOKEN = 'phase2-secret-token';

/** A spec-op that succeeds is observable as a fresh broadcast state with this name. */
function distinctSpec(navSurfaceSpec: any, name: string) {
  return { ...JSON.parse(JSON.stringify(navSurfaceSpec)), name };
}

describe('Phase 2 authentication boundary (token-gated privileged join)', () => {
  it('downgrades a tokenless editor claim to watch and DENIES its spec-op', async () => {
    const session = 'auth-no-token';
    server.hub.registerToken(session, TOKEN);

    const ed = await open();
    // editor claim WITHOUT a token on a tokened session -> server downgrades to watch.
    ed.send({ t: 'join', session, actor: 'NOTOK', role: 'editor' });
    const st = await waitFrame(ed, (f) => f.t === 'state');
    // downgraded to watch: excluded from presence (C14), proving the role was NOT honored.
    expect(st.presence).not.toContain('NOTOK');

    ed.frames.length = 0;
    ed.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'tokenless-hijack') });
    const denied = await waitFrame(ed, (f) => f.t === 'denied');
    expect(denied.op).toBe('spec-op');
    // the denial is against the DOWNGRADED watch role, not editor.
    expect(String(denied.reason)).toMatch(/watch/);
    // and no state carrying the rejected spec was ever broadcast.
    expect(
      ed.frames.find((f: any) => f.t === 'state' && f.spec && f.spec.name === 'tokenless-hijack'),
    ).toBeUndefined();

    ed.ws.close();
  });

  it('accepts an editor claim that presents the correct token (can spec-op)', async () => {
    const session = 'auth-good-token';
    server.hub.registerToken(session, TOKEN);

    const ed = await open();
    ed.send({ t: 'join', session, actor: 'AUTHED', role: 'editor', token: TOKEN });
    const st = await waitFrame(ed, (f) => f.t === 'state');
    // authenticated: the editor role is honored, so it appears in presence...
    expect(st.presence).toContain('AUTHED');

    ed.frames.length = 0;
    ed.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'authed-edit') });
    // ...and the spec-op lands (a fresh broadcast state carries the new spec).
    const applied = await waitFrame(ed, (f) => f.t === 'state' && f.spec && f.spec.name === 'authed-edit');
    expect(applied.spec.name).toBe('authed-edit');

    ed.ws.close();
  });

  it('rejects a WRONG token the same as none (downgraded, spec-op denied)', async () => {
    const session = 'auth-wrong-token';
    server.hub.registerToken(session, TOKEN);

    const ed = await open();
    ed.send({ t: 'join', session, actor: 'WRONG', role: 'editor', token: 'not-the-token' });
    const st = await waitFrame(ed, (f) => f.t === 'state');
    expect(st.presence).not.toContain('WRONG');

    ed.frames.length = 0;
    ed.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'wrong-token-hijack') });
    const denied = await waitFrame(ed, (f) => f.t === 'denied');
    expect(denied.op).toBe('spec-op');

    ed.ws.close();
  });

  it('lets a server-vouched actor (the studio agent) spec-op WITHOUT a token', async () => {
    const session = 'auth-vouched';
    server.hub.registerToken(session, TOKEN);
    // The studio vouches its OWN agent actor server-side (it cannot carry a token
    // through the frozen browser runtime) — so this actor is privileged token-free.
    server.hub.vouchActor(session, 'STUDIO-AGENT');

    const ag = await open();
    ag.send({ t: 'join', session, actor: 'STUDIO-AGENT', role: 'editor' });
    const st = await waitFrame(ag, (f) => f.t === 'state');
    expect(st.presence).toContain('STUDIO-AGENT');

    ag.frames.length = 0;
    ag.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'agent-edit') });
    const applied = await waitFrame(ag, (f) => f.t === 'state' && f.spec && f.spec.name === 'agent-edit');
    expect(applied.spec.name).toBe('agent-edit');
    // a non-vouched actor on the same session is still gated (token is the boundary).
    ag.ws.close();
  });

  it('lets a watch role join a tokened session with NO token (no capability => no gate)', async () => {
    const session = 'auth-watch';
    server.hub.registerToken(session, TOKEN);

    const w = await open();
    w.send({ t: 'join', session, actor: 'WX', role: 'watch' });
    // watch holds no write/steer/publish capability, so it is never gated: it joins
    // and receives state without a token.
    const st = await waitFrame(w, (f) => f.t === 'state');
    expect(Array.isArray(st.presence)).toBe(true);
    w.ws.close();
  });

  it('a NON-tokened session is unchanged: an editor can spec-op without any token', async () => {
    const session = 'auth-untokened'; // never registerToken'd
    const ed = await open();
    ed.send({ t: 'join', session, actor: 'E', role: 'editor' });
    await waitFrame(ed, (f) => f.t === 'state');

    ed.frames.length = 0;
    ed.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'untokened-edit') });
    const applied = await waitFrame(ed, (f) => f.t === 'state' && f.spec && f.spec.name === 'untokened-edit');
    expect(applied.spec.name).toBe('untokened-edit');

    ed.ws.close();
  });
});
