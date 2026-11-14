// test/studio-ext.test.ts — STUDIO TOOLING server extension (architecture §1.1; protocol §8.2/§13).
//
// These are the studio-specific server tests, separated from the framework-core
// tests (test/server.test.ts, test/studio-wrapper.test.ts) per the framework/tooling
// boundary (C17). They exercise the studio half that composes onto the framework hub
// via `hub.use(createStudioExt(hub))`:
//   - screencast frame RELAY to watch-role clients only (+ replay of the cached
//     frame to a watcher that joins after it);
//   - the unified session REGISTRY (list-sessions / listSessions shape + ordering,
//     markAgent, presence-vs-watchers, hasFrame, per-session frame isolation);
//   - list-checkpoints (publishable versions of record, scaffolding excluded);
//   - the per-session token AUTHENTICATION boundary (privileged claim downgraded to
//     watch unless it presents the token or is a server-vouched actor).
//
// Loud-skip (test-coverage policy): there is NO skip branch. Unavailable server/ws
// => FAIL, never a false green.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { WebSocket } from 'ws';
import { readFileSync, mkdtempSync, writeFileSync, symlinkSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join as pathJoin } from 'node:path';
import { fileURLToPath } from 'node:url';
import { readFile } from 'node:fs/promises';

import { start } from '../server/index';
import { Session } from '../server/session';
import { SessionHub } from '../server/hub';
import {
  createStudioExt,
  fanOutToClients,
  mintSessionCredentials,
  tokenMatches,
  type StudioExt,
} from '../studio/server-ext';
import { dispatchStudioIntent } from '../studio/intent-dispatch';

const fixturesDir = fileURLToPath(
  new URL('../examples/markdown-editor/tests/fixtures/', import.meta.url),
);
const baseSpec = JSON.parse(readFileSync(fixturesDir + 'baseline.json', 'utf8'));

let server: any;
let studio: StudioExt;
let wsBase: string;
let navSurface: any;

beforeAll(async () => {
  server = await start({ port: 0 });
  // Compose the studio extension onto the framework hub (the production wiring that
  // bin/studio.ts performs). The framework `start()` itself stays pure (C17).
  studio = createStudioExt(server.hub);
  server.hub.use(studio);
  wsBase = server.url.replace(/^http/, 'ws') + '/ws';
  navSurface = JSON.parse(
    (await readFile(new URL('../examples/markdown-editor/tests/fixtures/nav-surface.json', import.meta.url))).toString(),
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
async function waitFrame(
  client: any,
  pred: (f: any) => boolean,
  { timeout = 5000, interval = 25 }: { timeout?: number; interval?: number } = {},
) {
  const startT = Date.now();
  while (Date.now() - startT < timeout) {
    const hit = client.frames.find(pred);
    if (hit) return hit;
    await new Promise((r) => setTimeout(r, interval));
  }
  throw new Error(
    'timed out waiting for frame; got: ' +
      JSON.stringify(client.frames.map((f: any) => f.t)),
  );
}

/** Query the live registry over a fresh, never-joined connection. */
async function querySessions(): Promise<any[]> {
  const q = await open();
  q.send({ t: 'list-sessions' });
  const list = await waitFrame(q, (f) => f.t === 'session-list');
  q.ws.close();
  return list.sessions;
}

// ----------------------------------------------------------------------------
// Screencast relay (C14 / §6 / §10)
// ----------------------------------------------------------------------------
describe('screencast frame relay (studio ext)', () => {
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
    studio.broadcastFrame(session, 'data:image/jpeg;base64,AAAA');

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
    studio.broadcastFrame(session, 'data:image/jpeg;base64,BBBB');

    // a watcher joins later and must immediately receive the cached current frame.
    const w = await open();
    w.send({ t: 'join', session, actor: 'W2', role: 'watch' });
    const wf = await waitFrame(w, (f) => f.t === 'frame');
    expect(wf.data).toBe('data:image/jpeg;base64,BBBB');

    e.ws.close();
    w.ws.close();
  });
});

// ----------------------------------------------------------------------------
// Session registry (protocol §8.2 read-only queries)
// ----------------------------------------------------------------------------
describe('SessionHub registry via studio ext — shape + ordering (unit)', () => {
  it('orders rows by createdAt and emits the SessionMeta shape', () => {
    const hub = new SessionHub({ fixturesDir });
    const ext = createStudioExt(hub);
    hub.use(ext);
    // insert out of creation order to prove the listing sorts, not insertion-orders.
    hub.sessions.set('later', new Session('later', { baseSpec, fixturesDir, createdAt: 200 }));
    hub.sessions.set('early', new Session('early', { baseSpec, fixturesDir, createdAt: 100 }));

    const list = ext.listSessions();
    expect(list.map((m) => m.id)).toEqual(['early', 'later']);
    expect(list[0]).toMatchObject({
      id: 'early',
      seed: 'baseline',
      label: '',
      createdAt: 100,
      presence: [],
      watchers: 0,
      hasFrame: false,
      agent: false,
    });
  });

  it('markAgent stamps agent + label on the registry row', () => {
    const hub = new SessionHub({ fixturesDir });
    const ext = createStudioExt(hub);
    hub.use(ext);
    hub.sessions.set('a', new Session('a', { baseSpec, fixturesDir, createdAt: 1 }));

    ext.markAgent('a', 'studio agent');

    const row = ext.listSessions().find((m) => m.id === 'a');
    expect(row!.agent).toBe(true);
    expect(row!.label).toBe('studio agent');

    // no-op on an unknown session (does not throw).
    expect(() => ext.markAgent('missing')).not.toThrow();
  });
});

describe('list-sessions over /ws (no join required)', () => {
  it('returns existing sessions and reflects the pinned seed', async () => {
    const ed = await open();
    ed.send({ t: 'join', session: 'r-exist', actor: 'E', role: 'editor', seed: 'nav-surface' });
    await waitFrame(ed, (f) => f.t === 'state');

    const sessions = await querySessions();
    const row = sessions.find((s: any) => s.id === 'r-exist');
    expect(row).toBeTruthy();
    expect(row.seed).toBe('nav-surface');
    ed.ws.close();
  });

  it('separates presence (participants) from watchers (observe-only, C14)', async () => {
    const ed = await open();
    const w = await open();
    ed.send({ t: 'join', session: 'r-pw', actor: 'ED', role: 'editor' });
    w.send({ t: 'join', session: 'r-pw', actor: 'WX', role: 'watch' });
    await waitFrame(ed, (f) => f.t === 'state');
    await waitFrame(w, (f) => f.t === 'state');

    const sessions = await querySessions();
    const row = sessions.find((s: any) => s.id === 'r-pw');
    expect(row.presence).toContain('ED');
    expect(row.presence).not.toContain('WX');
    expect(row.watchers).toBe(1);
    ed.ws.close();
    w.ws.close();
  });

  it('hasFrame flips after a screencast frame is broadcast', async () => {
    const ed = await open();
    ed.send({ t: 'join', session: 'r-frame', actor: 'E', role: 'editor' });
    await waitFrame(ed, (f) => f.t === 'state');

    let row = (await querySessions()).find((s: any) => s.id === 'r-frame');
    expect(row.hasFrame).toBe(false);

    studio.broadcastFrame('r-frame', 'data:image/jpeg;base64,ZZZZ');

    row = (await querySessions()).find((s: any) => s.id === 'r-frame');
    expect(row.hasFrame).toBe(true);
    ed.ws.close();
  });
});

// ----------------------------------------------------------------------------
// Phase 4 — agent telemetry relay (protocol §8.2; architecture §5). Unlike screencast frames
// (watch-only), agent-stream (CoT/tokens) + agent-log fan out to EVERY client in the
// session — the deliberately accepted exfiltration tradeoff for a local dev tool (§8).
// ----------------------------------------------------------------------------
describe('agent telemetry relay (agent-stream / agent-log)', () => {
  it('relays agent-stream to EVERY role in the session (not watch-only, §8)', async () => {
    const session = 'cot-all-roles';
    const ed = await open();
    const w = await open();
    ed.send({ t: 'join', session, actor: 'ED', role: 'editor' });
    w.send({ t: 'join', session, actor: 'WX', role: 'watch' });
    await waitFrame(ed, (f) => f.t === 'state');
    await waitFrame(w, (f) => f.t === 'state');

    ed.frames.length = 0;
    w.frames.length = 0;
    studio.broadcastAgentStream(session, 'cot', 'thinking about the nav surface…');

    const a = await waitFrame(ed, (f) => f.t === 'agent-stream');
    const b = await waitFrame(w, (f) => f.t === 'agent-stream');
    expect(a).toMatchObject({ kind: 'cot', text: 'thinking about the nav surface…', session });
    expect(b).toMatchObject({ kind: 'cot', text: 'thinking about the nav surface…' });

    ed.ws.close();
    w.ws.close();
  });

  it('relays agent-log lines to clients in the session', async () => {
    const session = 'cot-log';
    const w = await open();
    w.send({ t: 'join', session, actor: 'WX', role: 'watch' });
    await waitFrame(w, (f) => f.t === 'state');

    w.frames.length = 0;
    studio.broadcastAgentLog(session, 'info', 'iteration 1: generating spec…');
    const log = await waitFrame(w, (f) => f.t === 'agent-log');
    expect(log).toMatchObject({ level: 'info', text: 'iteration 1: generating spec…', session });
    w.ws.close();
  });

  it('agent telemetry for an unknown session is a no-op (does not throw)', () => {
    expect(() => studio.broadcastAgentStream('no-such-session', 'token', 'x')).not.toThrow();
    expect(() => studio.broadcastAgentLog('no-such-session', 'info', 'x')).not.toThrow();
  });
});

describe('per-session frame isolation (slice guarantee)', () => {
  it('a frame for s1 reaches s1 watcher ONLY, never an s2 watcher', async () => {
    const w1 = await open();
    const w2 = await open();
    w1.send({ t: 'join', session: 'iso-1', actor: 'W1', role: 'watch' });
    w2.send({ t: 'join', session: 'iso-2', actor: 'W2', role: 'watch' });
    await waitFrame(w1, (f) => f.t === 'state');
    await waitFrame(w2, (f) => f.t === 'state');

    w1.frames.length = 0;
    w2.frames.length = 0;
    studio.broadcastFrame('iso-1', 'data:image/jpeg;base64,ISO1');

    const got = await waitFrame(w1, (f) => f.t === 'frame');
    expect(got.session).toBe('iso-1');
    expect(got.data).toBe('data:image/jpeg;base64,ISO1');

    // the s2 watcher must NEVER receive the s1 frame.
    await new Promise((r) => setTimeout(r, 150));
    expect(w2.frames.find((f: any) => f.t === 'frame')).toBeUndefined();

    w1.ws.close();
    w2.ws.close();
  });
});

// ----------------------------------------------------------------------------
// list-checkpoints (publishable versions of record, protocol §8.2)
// ----------------------------------------------------------------------------
describe('list-checkpoints over /ws (no join required)', () => {
  it('lists publishable fixtures, scaffolding excluded', async () => {
    const c = await open();
    c.send({ t: 'list-checkpoints' });
    const list = await waitFrame(c, (f) => f.t === 'checkpoint-list');
    const names = list.checkpoints.map((cp: any) => cp.name);
    // 'baseline' is a publishable version of record; seed/nav-surface are scaffolding.
    expect(names).toContain('baseline');
    expect(names).not.toContain('seed');
    expect(names).not.toContain('nav-surface');
    // #5: EVERY entry carries additive numeric mtime + bytes (not just baseline).
    expect(list.checkpoints.length).toBeGreaterThan(0);
    for (const cp of list.checkpoints) {
      expect(typeof cp.mtime).toBe('number');
      expect(typeof cp.bytes).toBe('number');
      expect(cp.bytes).toBeGreaterThan(0);
    }
    const baseline = list.checkpoints.find((cp: any) => cp.name === 'baseline');
    expect(typeof baseline.mtime).toBe('number');
    expect(typeof baseline.bytes).toBe('number');
    expect(baseline.bytes).toBeGreaterThan(0);
    c.ws.close();
  });

  // #5 backward tolerance: a client that reads ONLY `name` still parses the
  // response and gets the unchanged name set — the additive mtime/bytes fields
  // are ignorable, so legacy pickers keep working.
  it('stays backward-tolerant: a name-only client parses the same name set', async () => {
    const c = await open();
    c.send({ t: 'list-checkpoints' });
    const list = await waitFrame(c, (f) => f.t === 'checkpoint-list');
    const nameOnly = list.checkpoints.map((cp: any) => cp.name).sort();
    expect(nameOnly).toContain('baseline');
    expect(nameOnly).not.toContain('seed');
    expect(nameOnly).not.toContain('nav-surface');
    c.ws.close();
  });
});

// ----------------------------------------------------------------------------
// Phase 2 — the per-session authentication boundary (protocol §8.3, the
// load-bearing security gate). On a TOKENED session a privileged (write/steer/
// publish) role claim must present a valid token (or be a server-vouched actor)
// or it is SILENTLY downgraded to `watch`; `watch`/`viewer` need no token; and a
// session with NO registered token behaves exactly as before (non-breaking).
//
// The token is the boundary, NOT the self-asserted join role. Real ws clients
// (which CAN carry a token, unlike the frozen browser runtime) drive it.
// ----------------------------------------------------------------------------
const TOKEN = 'phase2-secret-token';

/** A spec-op that succeeds is observable as a fresh broadcast state with this name. */
function distinctSpec(navSurfaceSpec: any, name: string) {
  return { ...JSON.parse(JSON.stringify(navSurfaceSpec)), name };
}

describe('tokenMatches (constant-time session token compare)', () => {
  it('accepts the equal token', () => {
    expect(tokenMatches('s3cret-token', 's3cret-token')).toBe(true);
  });
  it('refuses an unequal token of the same length', () => {
    expect(tokenMatches('s3cret-tokem', 's3cret-token')).toBe(false);
  });
  it('refuses a token of a different length', () => {
    expect(tokenMatches('s3cret-toke', 's3cret-token')).toBe(false);
    expect(tokenMatches('s3cret-token!', 's3cret-token')).toBe(false);
    expect(tokenMatches('', 's3cret-token')).toBe(false);
  });
  it('never matches an empty issued token', () => {
    expect(tokenMatches('', '')).toBe(false);
  });
});

describe('Phase 2 authentication boundary (token-gated privileged join)', () => {
  it('downgrades a tokenless editor claim to watch and DENIES its spec-op', async () => {
    const session = 'auth-no-token';
    studio.registerToken(session, TOKEN);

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
    studio.registerToken(session, TOKEN);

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
    studio.registerToken(session, TOKEN);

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

  it('a tokenless client that joins with the agent actor name is bound to watch (SUITE-1)', async () => {
    const session = 'auth-vouched-name';
    studio.registerToken(session, TOKEN);
    studio.vouchConnection(session); // the agent's secret exists; the attacker knows only the NAME

    // The name is public: it is broadcast in presence and in the pre-join session-list.
    const agent = await open();
    agent.send({ t: 'join', session, actor: 'STUDIO-AGENT', role: 'watch' });
    await waitFrame(agent, (f) => f.t === 'state');

    const atk = await open();
    atk.send({ t: 'join', session, actor: 'STUDIO-AGENT', role: 'editor' });
    await waitFrame(atk, (f) => f.t === 'state');
    atk.frames.length = 0;
    atk.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'name-only-hijack') });
    const denied = await waitFrame(atk, (f) => f.t === 'denied');
    expect(denied.op).toBe('spec-op');
    agent.ws.close();
    atk.ws.close();
  });

  it('a vouch secret is single use and a wrong secret is bound to watch (SUITE-1)', async () => {
    const session = 'auth-vouch-once';
    studio.registerToken(session, TOKEN);
    const secret = studio.vouchConnection(session);

    const wrong = await open();
    wrong.send({ t: 'join', session, actor: 'X', role: 'editor', vouch: 'f'.repeat(secret.length) });
    await waitFrame(wrong, (f) => f.t === 'state');
    wrong.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'wrong-vouch') });
    expect((await waitFrame(wrong, (f) => f.t === 'denied')).op).toBe('spec-op');
    expect(studio.hasVouch(session, secret)).toBe(true); // a wrong attempt spends nothing

    const first = await open();
    first.send({ t: 'join', session, actor: 'A1', role: 'editor', vouch: secret });
    await waitFrame(first, (f) => f.t === 'state');
    expect(studio.hasVouch(session, secret)).toBe(false); // spent by the first join

    const replay = await open();
    replay.send({ t: 'join', session, actor: 'A2', role: 'editor', vouch: secret });
    await waitFrame(replay, (f) => f.t === 'state');
    replay.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'replayed-vouch') });
    expect((await waitFrame(replay, (f) => f.t === 'denied')).op).toBe('spec-op');
    for (const c of [wrong, first, replay]) c.ws.close();
  });

  it('a secret vouched on one session does not authenticate another (SUITE-1)', async () => {
    studio.registerToken('auth-vouch-a', TOKEN);
    studio.registerToken('auth-vouch-b', TOKEN);
    const secret = studio.vouchConnection('auth-vouch-a');
    const c = await open();
    c.send({ t: 'join', session: 'auth-vouch-b', actor: 'X', role: 'editor', vouch: secret });
    await waitFrame(c, (f) => f.t === 'state');
    c.send({ t: 'spec-op', session: 'auth-vouch-b', spec: distinctSpec(navSurface, 'cross-session') });
    expect((await waitFrame(c, (f) => f.t === 'denied')).op).toBe('spec-op');
    c.ws.close();
  });

  it('lets the studio agent, joining with its one-time vouch secret, spec-op WITHOUT a token', async () => {
    const session = 'auth-vouched';
    studio.registerToken(session, TOKEN);
    // The studio mints a secret for its OWN agent connection (it cannot carry the token
    // through the frozen browser runtime) — so this connection is privileged token-free.
    const secret = studio.vouchConnection(session);

    const ag = await open();
    ag.send({ t: 'join', session, actor: 'STUDIO-AGENT', role: 'editor', vouch: secret });
    const st = await waitFrame(ag, (f) => f.t === 'state');
    expect(st.presence).toContain('STUDIO-AGENT');

    ag.frames.length = 0;
    ag.send({ t: 'spec-op', session, spec: distinctSpec(navSurface, 'agent-edit') });
    const applied = await waitFrame(ag, (f) => f.t === 'state' && f.spec && f.spec.name === 'agent-edit');
    expect(applied.spec.name).toBe('agent-edit');
    ag.ws.close();
  });

  it('lets a watch role join a tokened session with NO token (no capability => no gate)', async () => {
    const session = 'auth-watch';
    studio.registerToken(session, TOKEN);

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

// ----------------------------------------------------------------------------
// Studio web shell served at /studio/ via a generic static mount (protocol §13).
// The framework server serves studio/web/ ONLY because the studio passes it as a
// mount — the framework core has no studio-specific code (C17). This boots its own
// server with the mount (the shared `server` above is deliberately mount-free).
// ----------------------------------------------------------------------------
const studioWebDir = fileURLToPath(new URL('../studio/web/', import.meta.url));

describe('studio web shell served at /studio/ (static mount)', () => {
  let mounted: any;
  let base: string;

  beforeAll(async () => {
    mounted = await start({
      port: 0,
      staticMounts: [{ prefix: '/studio/', dir: studioWebDir }],
    });
    base = mounted.url;
  });

  afterAll(async () => {
    if (mounted) await mounted.close();
  });

  it('serves studio/web/watch.html at /studio/watch.html', async () => {
    const res = await fetch(`${base}/studio/watch.html`);
    expect(res.status).toBe(200);
    expect(res.headers.get('content-type')).toMatch(/text\/html/);
    const body = await res.text();
    // the watch surface joins as a watch-role observer — a load-bearing string.
    expect(body).toContain("role: 'watch'");
    expect(body).toContain('Superfield Studio — Watch');
  });

  it('serves the Phase 5b session switcher wired to the list-sessions registry (§5)', async () => {
    const res = await fetch(`${base}/studio/watch.html`);
    const body = await res.text();
    // The switcher element + its read-only registry query/response wiring are load-bearing:
    // it polls list-sessions, renders {t:"session-list"}, and switches sessions client-side.
    expect(body).toContain('id="sessionPicker"');
    expect(body).toContain("t: 'list-sessions'");
    expect(body).toContain("msg.t === 'session-list'");
    expect(body).toContain('function switchSession');
  });

  it('serves the isomorphic app wrapper at /studio/app.html (Phase 6)', async () => {
    const res = await fetch(`${base}/studio/app.html`);
    expect(res.status).toBe(200);
    expect(res.headers.get('content-type')).toMatch(/text\/html/);
    const body = await res.text();
    // The wrapper embeds the REAL framework app and toggles live vs a seeded checkpoint
    // — one session model (§5). Load-bearing wiring:
    expect(body).toContain('id="sourcePicker"'); // live + checkpoints picker
    expect(body).toContain("t: 'list-checkpoints'"); // read-only versions-of-record query
    expect(body).toContain('/chord-client-js/index.html?'); // embeds the framework app (not conflated)
    expect(body).toContain("p.set('seed'"); // a checkpoint opens a FRESH seeded session
    // The operator control socket joins as operator and carries the two side-channel intents.
    expect(body).toContain("role: 'operator'");
    expect(body).toContain("t: 'steer'");
    expect(body).toContain("t: 'commit'");
  });

  it('the app wrapper keeps the token in the parent, never in the embedded app URL (§10)', async () => {
    const body = await (await fetch(`${base}/studio/app.html`)).text();
    // The embedded app is a read-only viewer; the operator token must NOT be propagated
    // into the iframe src (it stays on the parent's control socket only).
    expect(body).toContain("p.set('role', 'viewer')");
    // appUrlFor builds the iframe URL from session/seed/actor/role only — assert the
    // token param is never appended to the reference-client app URL.
    expect(body).not.toMatch(/index\.html[^'"`]*token/);
  });

  it('exposes the issue #8 operator-panel seams (shared send, disjoint mounts, dispatch, option builder)', async () => {
    const body = await (await fetch(`${base}/studio/app.html`)).text();
    // The single shared send() contract is kept (all features emit through it).
    expect(body).toContain('function send(');
    // DISJOINT per-feature mount containers inside <aside id="ops"> (#2 + #4).
    expect(body).toContain('id="ops-annotate"');
    expect(body).toContain('id="ops-transcript"');
    // A single socket onmessage dispatch keyed by msg.t with an extension point.
    expect(body).toContain('const socketHandlers');
    expect(body).toContain('function dispatchSocketMessage');
    expect(body).toContain('dispatchSocketMessage(msg)');
    // The existing branches remain reachable through the dispatch table (behaviour kept).
    expect(body).toContain("'checkpoint-list':");
    expect(body).toContain("'agent-log':");
    // The extracted per-option builder seam (#5 label, #6 fork control extend it).
    expect(body).toContain('function buildCheckpointOption');
    expect(body).toContain('buildCheckpointOption(cp)');
    // #5 renders mtime/size into the option LABEL via textContent-only formatters
    // (no innerHTML / no HTML injection of the additive metadata).
    expect(body).toContain('function formatRelativeTime');
    expect(body).toContain('function formatBytes');
    expect(body).toContain('cp.mtime');
    expect(body).toContain('cp.bytes');
    expect(body).toContain('opt.textContent +=');
  });

  it('#6: serves the fork/new-editable-session control wired to the operator socket (§10.1)', async () => {
    const body = await (await fetch(`${base}/studio/app.html`)).text();
    // A gated fork control lives in the header (operator-only; disabled without a token).
    expect(body).toContain('id="forkBtn"');
    expect(body).toContain('forkBtn.disabled = !on'); // gated with steer/commit
    // The #6 SLOT of buildCheckpointOption stamps the forkable checkpoint on the option row.
    expect(body).toContain('opt.dataset.checkpoint = cp.name');
    // Clicking fork emits a `fork` frame (from the selected version of record) through send().
    expect(body).toMatch(/send\(\{\s*t:\s*'fork'/);
    // A DISJOINT dispatch branch handles the server's session-forked reply.
    expect(body).toContain("'session-forked':");
    // SECURITY (§10): the fork's minted token opens the NEW session in the PARENT url only —
    // it must NEVER be appended to the embedded (viewer) app iframe URL.
    expect(body).toContain("location.href = '/studio/app.html?'");
    expect(body).not.toMatch(/index\.html[^'"`]*token/);
  });

  it('rejects a traversal escape out of the studio mount (C5)', async () => {
    // %2e%2e%2f = ../  — the leading `..` segments are stripped, so the request is
    // neutralized to a within-mount miss (never the repo's real package.json).
    const res = await fetch(`${base}/studio/%2e%2e%2f%2e%2e%2fpackage.json`);
    expect(res.status).not.toBe(200);
    const body = await res.text();
    expect(body).not.toContain('"superfield-studio"');
  });

  it('does NOT serve the studio mount on a framework-only server (no mount)', async () => {
    // The shared `server` (booted without staticMounts) must 403 /studio/* —
    // proving the framework core does not serve the studio shell on its own (C17).
    const res = await fetch(`${server.url}/studio/watch.html`);
    expect(res.status).toBe(403);
  });
});

// ----------------------------------------------------------------------------
// start({configure}) arms the hub BEFORE the socket listens (§10): the studio
// composes its extension + registers the token/vouch inside `configure`, so the
// auth gate is live for the very first connection — no unauthenticated window.
// ----------------------------------------------------------------------------
describe('start({configure}) arms the auth gate before listening (§10)', () => {
  let srv: any;
  let cfgWsBase: string;

  beforeAll(async () => {
    srv = await start({
      port: 0,
      configure: (hub) => {
        const ext = createStudioExt(hub);
        hub.use(ext);
        ext.registerToken('cfg-sess', 'CFG-TOKEN');
      },
    });
    cfgWsBase = srv.url.replace(/^http/, 'ws') + '/ws';
  });

  afterAll(async () => {
    if (srv) await srv.close();
  });

  it('downgrades a tokenless editor on the FIRST connection (gate already armed)', async () => {
    const ws = new WebSocket(cfgWsBase);
    const frames: any[] = [];
    ws.on('message', (d: any) => {
      try {
        frames.push(JSON.parse(d.toString()));
      } catch {
        /* ignore */
      }
    });
    await new Promise((resolve, reject) => {
      ws.on('open', () => resolve(null));
      ws.on('error', reject);
    });
    // First-ever join on this server: editor claim with no token on a tokened session.
    ws.send(JSON.stringify({ t: 'join', session: 'cfg-sess', actor: 'FIRST', role: 'editor' }));
    const client = { ws, frames };
    const st = await waitFrame(client, (f) => f.t === 'state');
    // The gate ran (configure executed before listen): the editor was downgraded to
    // watch, so it is excluded from presence — proving no unauthenticated window.
    expect(st.presence).not.toContain('FIRST');
    ws.close();
  });
});

// ----------------------------------------------------------------------------
// Static-mount symlink escape (C5 defense-in-depth): the logical `..` guard is not
// enough because stat/readFile follow symlinks. A symlink INSIDE a mounted dir that
// points OUTSIDE it must NOT be served. Real symlinks on a temp dir drive this.
// ----------------------------------------------------------------------------
describe('static mount rejects a symlink that escapes the mount (C5)', () => {
  let srv: any;
  let base: string;
  let mountRoot: string;
  let secretRoot: string;

  beforeAll(async () => {
    mountRoot = mkdtempSync(pathJoin(tmpdir(), 'sf-mount-'));
    writeFileSync(pathJoin(mountRoot, 'ok.txt'), 'inside-the-mount');
    // A secret OUTSIDE the mount, and a symlink to it placed INSIDE the mount.
    secretRoot = mkdtempSync(pathJoin(tmpdir(), 'sf-secret-'));
    writeFileSync(pathJoin(secretRoot, 'secret.txt'), 'TOPSECRET-OUTSIDE');
    // No try/catch: if the platform cannot make symlinks, the setup FAILS loudly
    // rather than letting the escape test pass vacuously (test-coverage policy).
    symlinkSync(pathJoin(secretRoot, 'secret.txt'), pathJoin(mountRoot, 'escape.txt'));
    srv = await start({ port: 0, staticMounts: [{ prefix: '/m/', dir: mountRoot }] });
    base = srv.url;
  });

  afterAll(async () => {
    if (srv) await srv.close();
    rmSync(mountRoot, { recursive: true, force: true });
    rmSync(secretRoot, { recursive: true, force: true });
  });

  it('serves a real file inside the mount', async () => {
    const res = await fetch(`${base}/m/ok.txt`);
    expect(res.status).toBe(200);
    expect(await res.text()).toBe('inside-the-mount');
  });

  it('refuses to follow a symlink whose target escapes the mount', async () => {
    const res = await fetch(`${base}/m/escape.txt`);
    expect(res.status).not.toBe(200);
    const body = await res.text();
    expect(body).not.toContain('TOPSECRET-OUTSIDE');
  });
});

// ----------------------------------------------------------------------------
// Phase 3a/3b — side-channel intent bus + capability matrix (protocol §8.2).
// chat/steer/annotate/commit are token-gated and NON-authoritative: they ride the
// studio bus (recorded + delivered to subscribers) and NEVER mutate or broadcast
// authoritative state (C6). The capability matrix (Phase 3b) gates them specifically:
// chat/annotate/steer need `studio.steer`; commit needs `studio.publish`. Roles:
// operator = steer+publish, reviewer = steer only, editor = entity.save only (cannot
// steer), viewer/watch = nothing. The shared `studio` ext lets tests assert recording.
// ----------------------------------------------------------------------------
describe('side-channel intent bus + capability matrix', () => {
  it('records an operator\'s intents (steer+publish) and delivers them to subscribers', async () => {
    const session = 'intent-ok';
    const got: any[] = [];
    const unsub = studio.onIntent((i) => {
      if (i.session === session) got.push(i);
    });

    const op = await open();
    op.send({ t: 'join', session, actor: 'OP', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');

    op.send({ t: 'chat', session, text: 'hello agent' });
    op.send({ t: 'steer', session, text: 'use a tree, not a list' });
    op.send({ t: 'annotate', session, target: '#heading-h2', text: 'rename this' });
    op.send({ t: 'commit', session });

    // poll the server-side log until all four land (no outbound ack frame by design).
    const startT = Date.now();
    while (studio.intentsFor(session).length < 4 && Date.now() - startT < 5000) {
      await new Promise((r) => setTimeout(r, 20));
    }
    const log = studio.intentsFor(session);
    expect(log.map((i) => i.t)).toEqual(['chat', 'steer', 'annotate', 'commit']);
    expect(log[0]).toMatchObject({ t: 'chat', actor: 'OP', text: 'hello agent' });
    expect(log[2]).toMatchObject({ t: 'annotate', target: '#heading-h2', text: 'rename this' });
    // subscribers saw the same intents live.
    expect(got.map((i) => i.t)).toEqual(['chat', 'steer', 'annotate', 'commit']);

    unsub();
    op.ws.close();
  });

  it('records an optional version-of-record name on a commit intent (Phase 6 publish-back)', async () => {
    const session = 'intent-commit-name';
    const op = await open();
    op.send({ t: 'join', session, actor: 'OP', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');

    // commit MAY carry a `name` (the checkpoint the operator publishes under); the server
    // only records it — studio/bin performs the actual publish (C15).
    op.send({ t: 'commit', session, name: '  release-2  ' });
    const startT = Date.now();
    while (studio.intentsFor(session).length < 1 && Date.now() - startT < 5000) {
      await new Promise((r) => setTimeout(r, 20));
    }
    const [intent] = studio.intentsFor(session);
    expect(intent).toMatchObject({ t: 'commit', actor: 'OP', name: 'release-2' }); // trimmed

    // a bare commit (no name) records no name field — bin falls back to its default.
    op.send({ t: 'commit', session });
    while (studio.intentsFor(session).length < 2 && Date.now() - startT < 5000) {
      await new Promise((r) => setTimeout(r, 20));
    }
    expect('name' in studio.intentsFor(session)[1]).toBe(false);
    op.ws.close();
  });

  it('is NON-authoritative: an intent never broadcasts state and never mutates docs (C6)', async () => {
    const session = 'intent-nonauth';
    const a = await open();
    const b = await open();
    a.send({ t: 'join', session, actor: 'A', role: 'operator' });
    b.send({ t: 'join', session, actor: 'B', role: 'editor' });
    const before = await waitFrame(b, (f) => f.t === 'state');

    b.frames.length = 0;
    a.send({ t: 'steer', session, text: 'do something' });
    a.send({ t: 'chat', session, text: 'hi' });

    // B (a co-joined actor) must receive NO state frame as a result of A's intents.
    await new Promise((r) => setTimeout(r, 200));
    expect(b.frames.find((f: any) => f.t === 'state')).toBeUndefined();
    // and the authoritative documents are unchanged from the pre-intent snapshot.
    const docsNow = (server.hub.sessions.get(session) as any).documents;
    expect(docsNow).toEqual(before.documents);

    a.ws.close();
    b.ws.close();
  });

  it('reviewer (studio.steer) may chat/annotate/steer but NOT commit (lacks studio.publish)', async () => {
    const session = 'intent-reviewer';
    const r = await open();
    r.send({ t: 'join', session, actor: 'REV', role: 'reviewer' });
    await waitFrame(r, (f) => f.t === 'state');

    r.send({ t: 'steer', session, text: 'reviewer steer' });
    r.send({ t: 'annotate', session, target: '#x', text: 'note' });
    // these two land on the bus...
    const startT = Date.now();
    while (studio.intentsFor(session).length < 2 && Date.now() - startT < 5000) {
      await new Promise((res) => setTimeout(res, 20));
    }
    expect(studio.intentsFor(session).map((i) => i.t)).toEqual(['steer', 'annotate']);

    // ...but commit is denied (operator-only capability).
    r.send({ t: 'commit', session });
    const denied = await waitFrame(r, (f) => f.t === 'denied');
    expect(denied.op).toBe('commit');
    expect(String(denied.reason)).toMatch(/studio\.publish/);
    // the denied commit was NOT recorded.
    expect(studio.intentsFor(session).map((i) => i.t)).toEqual(['steer', 'annotate']);
    r.ws.close();
  });

  it('editor (entity.save only) may NOT steer — the matrix is capability-specific, not blanket', async () => {
    const session = 'intent-editor';
    const ed = await open();
    ed.send({ t: 'join', session, actor: 'ED', role: 'editor' });
    await waitFrame(ed, (f) => f.t === 'state');

    ed.send({ t: 'steer', session, text: 'editor tries to steer' });
    const denied = await waitFrame(ed, (f) => f.t === 'denied');
    expect(denied.op).toBe('steer');
    expect(String(denied.reason)).toMatch(/studio\.steer/);
    expect(studio.intentsFor(session)).toHaveLength(0);
    ed.ws.close();
  });

  it('denies an intent from a watch-role client (observe-only, C14)', async () => {
    const session = 'intent-watch';
    const w = await open();
    w.send({ t: 'join', session, actor: 'WX', role: 'watch' });
    await waitFrame(w, (f) => f.t === 'state');

    w.send({ t: 'steer', session, text: 'try to steer as a watcher' });
    const denied = await waitFrame(w, (f) => f.t === 'denied');
    expect(denied.op).toBe('steer');
    expect(String(denied.reason)).toMatch(/studio\.steer/);
    expect(studio.intentsFor(session)).toHaveLength(0);
    w.ws.close();
  });

  it('denies an intent from a tokenless (downgraded) operator on a tokened session', async () => {
    const session = 'intent-tokened';
    studio.registerToken(session, 'INTENT-TOKEN');

    const op = await open();
    // tokenless operator claim -> downgraded to watch by the gate -> may not steer.
    op.send({ t: 'join', session, actor: 'NOPE', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');

    op.send({ t: 'steer', session, text: 'sneaky steer' });
    const denied = await waitFrame(op, (f) => f.t === 'denied');
    expect(denied.op).toBe('steer');
    expect(studio.intentsFor(session)).toHaveLength(0);
    op.ws.close();
  });

  it('an authenticated operator (correct token) CAN steer on a tokened session', async () => {
    const session = 'intent-tokened-ok';
    studio.registerToken(session, 'GOOD-TOKEN');

    const op = await open();
    op.send({ t: 'join', session, actor: 'AUTHED-OP', role: 'operator', token: 'GOOD-TOKEN' });
    await waitFrame(op, (f) => f.t === 'state');

    op.send({ t: 'steer', session, text: 'authorized steer' });
    const startT = Date.now();
    while (studio.intentsFor(session).length < 1 && Date.now() - startT < 5000) {
      await new Promise((r) => setTimeout(r, 20));
    }
    expect(studio.intentsFor(session).map((i) => i.t)).toEqual(['steer']);
    op.ws.close();
  });

  it('rejects malformed intents (chat without text, annotate without target)', async () => {
    const session = 'intent-bad';
    const op = await open();
    op.send({ t: 'join', session, actor: 'OP', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');

    op.send({ t: 'chat', session }); // missing text
    const e1 = await waitFrame(op, (f) => f.t === 'error');
    expect(String(e1.reason)).toMatch(/bad-intent:chat/);

    op.frames.length = 0;
    op.send({ t: 'annotate', session, text: 'note but no target' }); // missing target
    const e2 = await waitFrame(op, (f) => f.t === 'error');
    expect(String(e2.reason)).toMatch(/bad-intent:annotate/);

    expect(studio.intentsFor(session)).toHaveLength(0);
    op.ws.close();
  });

  it('rejects an intent sent before joining (not-joined)', async () => {
    const c = await open();
    c.send({ t: 'steer', session: 'whatever', text: 'no join' });
    const err = await waitFrame(c, (f) => f.t === 'error');
    expect(err.reason).toBe('not-joined');
    c.ws.close();
  });
});

// ----------------------------------------------------------------------------
// Issue #8 scout — the operator-intent dispatch seam (studio/intent-dispatch.ts).
// The routing extracted from studio/bin/studio.ts's onIntent closure, driven OFFLINE
// with fake steer/publish loops (no server, no browser, no model). Proves the routing
// is behaviour-preserving (steer -> steerLoop.steer once, commit -> publishLoop.commit
// once) and that new intent types have a defined-but-inert slot (#3 annotate).
// Loud: a routing regression FAILS here; there is no skip path.
// ----------------------------------------------------------------------------
describe('operator-intent dispatch seam (dispatchStudioIntent)', () => {
  function fakes() {
    const calls = { steer: [] as string[], commit: [] as any[] };
    const steerLoop = {
      steer: (t: string) => calls.steer.push(t),
      stop: () => {},
      idle: () => Promise.resolve(),
    };
    const publishLoop = {
      commit: (a?: { name?: string }) => calls.commit.push(a),
      stop: () => {},
      idle: () => Promise.resolve(),
    };
    return { calls, steerLoop, publishLoop };
  }

  it('routes a steer intent to steerLoop.steer exactly once (unchanged)', () => {
    const { calls, steerLoop, publishLoop } = fakes();
    dispatchStudioIntent(
      { t: 'steer', session: 'S', actor: 'OP', text: 'use a tree', at: 1 },
      { session: 'S', steerLoop: steerLoop as any, publishLoop: publishLoop as any },
    );
    expect(calls.steer).toEqual(['use a tree']);
    expect(calls.commit).toHaveLength(0);
  });

  it('routes a commit intent to publishLoop.commit exactly once with the name (unchanged)', () => {
    const { calls, steerLoop, publishLoop } = fakes();
    dispatchStudioIntent(
      { t: 'commit', session: 'S', actor: 'OP', name: 'v2', at: 2 },
      { session: 'S', steerLoop: steerLoop as any, publishLoop: publishLoop as any },
    );
    expect(calls.commit).toEqual([{ name: 'v2' }]);
    expect(calls.steer).toHaveLength(0);
  });

  it('ignores an intent for a DIFFERENT session (per-session subscription)', () => {
    const { calls, steerLoop, publishLoop } = fakes();
    dispatchStudioIntent(
      { t: 'steer', session: 'OTHER', actor: 'OP', text: 'x', at: 3 },
      { session: 'S', steerLoop: steerLoop as any, publishLoop: publishLoop as any },
    );
    expect(calls.steer).toHaveLength(0);
    expect(calls.commit).toHaveLength(0);
  });

  it('folds an annotate intent into steerLoop.steer exactly once (#3), never commits', () => {
    const { calls, steerLoop, publishLoop } = fakes();
    // #3 lands here: annotate folds target+note into ONE steer via the same steer path.
    dispatchStudioIntent(
      { t: 'annotate', session: 'S', actor: 'OP', target: '#h2', text: 'note', at: 4 },
      { session: 'S', steerLoop: steerLoop as any, publishLoop: publishLoop as any },
    );
    expect(calls.steer).toHaveLength(1);
    expect(calls.steer[0]).toContain('#h2');
    expect(calls.steer[0]).toContain('note');
    expect(calls.commit).toHaveLength(0);
  });
});

// ----------------------------------------------------------------------------
// Issue #8 scout — the client-mirror broadcast seam (server-ext broadcastToClients).
// #4 mirrors recorded chat intents to joined clients as a NON-authoritative frame.
// This asserts the primitive reaches joined clients AND hard-refuses an authoritative
// `state` frame (C6) — it can never become a state mutation path.
// ----------------------------------------------------------------------------
describe('client-mirror broadcast seam (broadcastToClients)', () => {
  it('mirrors a NON-authoritative frame to every joined client without a state broadcast (C6)', async () => {
    const session = 'mirror-ok';
    const op = await open();
    const w = await open();
    op.send({ t: 'join', session, actor: 'OP', role: 'operator' });
    w.send({ t: 'join', session, actor: 'WX', role: 'watch' });
    await waitFrame(op, (f) => f.t === 'state');
    await waitFrame(w, (f) => f.t === 'state');

    op.frames.length = 0;
    w.frames.length = 0;
    studio.broadcastToClients(session, { t: 'chat-mirror', session, actor: 'OP', text: 'hi all' });

    const a = await waitFrame(op, (f) => f.t === 'chat-mirror');
    const b = await waitFrame(w, (f) => f.t === 'chat-mirror');
    expect(a).toMatchObject({ t: 'chat-mirror', text: 'hi all', session });
    expect(b).toMatchObject({ t: 'chat-mirror', text: 'hi all' });
    // no authoritative state frame was produced by the mirror.
    await new Promise((r) => setTimeout(r, 100));
    expect(op.frames.find((f: any) => f.t === 'state')).toBeUndefined();
    expect(w.frames.find((f: any) => f.t === 'state')).toBeUndefined();

    op.ws.close();
    w.ws.close();
  });

  it('HARD-refuses to mirror an authoritative `state` frame (C6)', () => {
    expect(() => studio.broadcastToClients('mirror-ok', { t: 'state', spec: {} })).toThrow(/state/);
  });

  it('is a no-op for an unknown session (does not throw)', () => {
    expect(() => studio.broadcastToClients('no-such-session', { t: 'chat-mirror' })).not.toThrow();
  });
});

// ----------------------------------------------------------------------------
// Issue #8 scout — the runtime session-fork seam (server-ext forkSession), resolving
// #6's open_questions. A fork is a normal seeded session created AFTER boot whose token
// is minted+registered synchronously (§10: no unauthenticated privileged-join window).
// Asserts: (1) it registers a NEW seeded session that appears in listSessions with
// seed=<checkpoint>; (2) its privileged role is token-gated — a tokenless privileged
// claim downgrades to watch, the minted token is honored.
// ----------------------------------------------------------------------------
describe('runtime session-fork seam (forkSession — resolves #6)', () => {
  it('registers a new seeded session (seed=<checkpoint>) + mints/vouches its auth', () => {
    // Fork from a non-baseline version-of-record so the seed plumbing is proven to carry
    // a distinct ref through hub.getOrCreate (the shared server uses the example fixtures).
    const r = studio.forkSession({ from: 'nav-surface', agentActor: 'FORK-AGENT' });
    expect(r.sessionId).toMatch(/^nav-surface-fork-/);
    expect(r.seed).toBe('nav-surface'); // seeded from the requested checkpoint (C6-guarded)
    expect(typeof r.token).toBe('string');
    expect(r.token.length).toBeGreaterThan(0);
    expect(r.agentActor).toBe('FORK-AGENT');
    expect(typeof r.vouch).toBe('string'); // the one-time secret the fork's agent joins with
    expect(r.attachLoop).toBe(true); // editable fork attaches a loop by default

    // The new session is registered + gated + vouched.
    expect(studio.hasToken(r.sessionId)).toBe(true);
    expect(studio.hasVouch(r.sessionId, r.vouch!)).toBe(true);
    expect(studio.hasVouch(r.sessionId, 'FORK-AGENT')).toBe(false); // the name is not a credential
    const row = studio.listSessions().find((s) => s.id === r.sessionId);
    expect(row).toBeTruthy();
    expect(row!.seed).toBe('nav-surface');
  });

  it('a read-only fork can opt out of the generation loop (attachLoop=false)', () => {
    const r = studio.forkSession({ from: 'baseline', attachLoop: false });
    expect(r.attachLoop).toBe(false);
    expect(r.agentActor).toBeNull();
  });

  it('rejects a fork without a `from` checkpoint (loud, not a silent default)', () => {
    expect(() => studio.forkSession({} as any)).toThrow(/from/);
  });

  it('§10: a tokenless privileged join to the fork downgrades to watch; the minted token is honored', async () => {
    const r = studio.forkSession({ from: 'baseline' });

    // tokenless operator claim on the forked (tokened) session -> downgraded to watch.
    const no = await open();
    no.send({ t: 'join', session: r.sessionId, actor: 'NOPE', role: 'operator' });
    const st1 = await waitFrame(no, (f) => f.t === 'state');
    expect(st1.presence).not.toContain('NOPE');
    no.ws.close();

    // the operator that presents the MINTED token keeps the operator role (in presence).
    const ok = await open();
    ok.send({ t: 'join', session: r.sessionId, actor: 'OPER', role: 'operator', token: r.token });
    const st2 = await waitFrame(ok, (f) => f.t === 'state');
    expect(st2.presence).toContain('OPER');
    ok.ws.close();
  });
});

// ----------------------------------------------------------------------------
// Issue #6 — the WIRED /ws fork request path (new editable session from a checkpoint,
// protocol §8.2). The scout above tested the forkSession PRIMITIVE directly; these
// tests exercise the FEATURE: an authenticated operator sends a `fork` frame, the
// server mints the new session + its token synchronously, replies `session-forked`
// to that operator ONLY, and notifies in-process subscribers (studio/bin). The
// security invariants: forking is operator-gated (studio.publish); a tokenless/
// downgraded client cannot fork; the minted token gates the new session's privileged
// joins with NO unauthenticated window.
// ----------------------------------------------------------------------------
describe('#6 wired /ws fork request path (new editable session from a checkpoint, §10.1)', () => {
  it('an authenticated operator forks a checkpoint: session-forked reply, new tokened session with seed=<checkpoint> in listSessions, tokenless privileged join downgraded to watch', async () => {
    const base = 'fork-ws-base';
    // Authenticated operator on the (untokened) base session: the role is honored, so it
    // holds studio.publish and may fork. (In production the base session is itself
    // tokened; the fork gate is the same capability check either way.)
    const op = await open();
    op.send({ t: 'join', session: base, actor: 'OP', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');

    // Fork from a real, non-baseline version of record so the seed plumbing carries a
    // distinct ref end to end (nav-surface is a loadable fixture in the active project).
    op.send({ t: 'fork', session: base, from: 'nav-surface' });
    const forked = await waitFrame(op, (f) => f.t === 'session-forked');
    expect(typeof forked.session).toBe('string');
    expect(forked.session).not.toBe(base);
    expect(forked.seed).toBe('nav-surface'); // seeded from the requested checkpoint (C6-guarded)
    expect(typeof forked.token).toBe('string');
    expect(forked.token.length).toBeGreaterThan(0);

    // The new session is registered WITH a token (its privileged joins are gated)...
    expect(studio.hasToken(forked.session)).toBe(true);
    // ...and surfaces in the live registry with seed=<checkpoint>.
    const sessions = await querySessions();
    const row = sessions.find((s: any) => s.id === forked.session);
    expect(row).toBeTruthy();
    expect(row.seed).toBe('nav-surface');

    // SECURITY (§10): a tokenless privileged join to the fork is DOWNGRADED to watch —
    // there is no unauthenticated privileged-join window (the token was armed before the
    // reply was ever sent).
    const intruder = await open();
    intruder.send({ t: 'join', session: forked.session, actor: 'NOTOK', role: 'operator' });
    const stI = await waitFrame(intruder, (f) => f.t === 'state');
    expect(stI.presence).not.toContain('NOTOK'); // downgraded → excluded from presence
    intruder.frames.length = 0;
    intruder.send({ t: 'spec-op', session: forked.session, spec: distinctSpec(navSurface, 'fork-hijack') });
    const denied = await waitFrame(intruder, (f) => f.t === 'denied');
    expect(denied.op).toBe('spec-op'); // denied against the downgraded watch role

    // ...but the operator that presents the RETURNED token keeps the operator role.
    const authed = await open();
    authed.send({ t: 'join', session: forked.session, actor: 'AUTHED', role: 'operator', token: forked.token });
    const stA = await waitFrame(authed, (f) => f.t === 'state');
    expect(stA.presence).toContain('AUTHED');

    op.ws.close();
    intruder.ws.close();
    authed.ws.close();
  });

  it('SECURITY: a tokenless (downgraded) client cannot fork — the request is DENIED and no session leaks', async () => {
    const base = 'fork-ws-tokened';
    studio.registerToken(base, TOKEN);
    // An operator claim WITHOUT the token on a tokened session is downgraded to watch,
    // which holds no studio.publish capability — so it may not fork.
    const w = await open();
    w.send({ t: 'join', session: base, actor: 'WATCHER', role: 'operator' });
    await waitFrame(w, (f) => f.t === 'state');

    w.frames.length = 0;
    w.send({ t: 'fork', session: base, from: 'nav-surface' });
    const denied = await waitFrame(w, (f) => f.t === 'denied');
    expect(denied.op).toBe('fork');
    expect(String(denied.reason)).toMatch(/studio\.publish/);
    // no session-forked (and thus no secret token) was ever sent to the unauthorized client.
    await new Promise((r) => setTimeout(r, 100));
    expect(w.frames.find((f: any) => f.t === 'session-forked')).toBeUndefined();
    w.ws.close();
  });

  it('a fork frame without `from` is rejected loudly (no silent default)', async () => {
    const op = await open();
    op.send({ t: 'join', session: 'fork-ws-nofrom', actor: 'OP', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');
    op.frames.length = 0;
    op.send({ t: 'fork', session: 'fork-ws-nofrom' });
    const err = await waitFrame(op, (f) => f.t === 'error');
    expect(String(err.reason)).toMatch(/from/);
    op.ws.close();
  });

  it('notifies onFork subscribers (studio/bin) with the ForkResult so the fork attaches its own loop', async () => {
    const got: any[] = [];
    const unsub = studio.onFork((r) => got.push(r));
    const op = await open();
    op.send({ t: 'join', session: 'fork-ws-notify', actor: 'OP', role: 'operator' });
    await waitFrame(op, (f) => f.t === 'state');

    op.send({ t: 'fork', session: 'fork-ws-notify', from: 'baseline' });
    const forked = await waitFrame(op, (f) => f.t === 'session-forked');

    const startT = Date.now();
    while (!got.length && Date.now() - startT < 5000) await new Promise((r) => setTimeout(r, 20));
    expect(got).toHaveLength(1);
    expect(got[0].sessionId).toBe(forked.session);
    expect(got[0].attachLoop).toBe(true); // an editable fork attaches a loop by default
    // the fork gets its OWN minted+vouched agent actor (privileged token-free) for its loop.
    expect(typeof got[0].agentActor).toBe('string');
    expect(got[0].agentActor.length).toBeGreaterThan(0);
    expect(studio.hasVouch(forked.session, got[0].vouch)).toBe(true);
    // The secret reaches studio/bin in-process ONLY: never in the operator's `session-forked` reply.
    expect(JSON.stringify(forked)).not.toContain(got[0].vouch);

    unsub();
    op.ws.close();
  });
});

// ----------------------------------------------------------------------------
// Issue #64 — the SINGLE guarded client fan-out (server-ext fanOutToClients).
//
// Every studio relay (broadcastFrame [watch-only], broadcastAgentStream/agent-log
// [all roles], and the chat-mirror/broadcastToClients path) now routes through ONE
// helper that ALWAYS carries the C6 state-frame refusal. Before this, the guard lived
// in only the clientMirror copy; the other three had their own inline session.clients
// loops, so extending any of them to take a caller-supplied frame would silently lose
// the guard. These tests drive the helper directly AND assert (at the source level)
// that no unguarded inline fan-out loop survives — a test that goes RED the moment an
// authoritative `state` frame could leak to a client through a new/ungated path.
// ----------------------------------------------------------------------------
describe('single guarded client fan-out (fanOutToClients — issue #64)', () => {
  /** A fake joined client that records every frame it is sent. */
  function fakeClient(role: string) {
    const sent: any[] = [];
    return { role, sent, send: (f: any) => sent.push(f) } as any;
  }

  it('HARD-refuses an authoritative `state` frame BEFORE touching any client (C6)', () => {
    const c = fakeClient('watch');
    const session = { clients: new Set([c]) } as any;
    expect(() => fanOutToClients(session, { t: 'state', spec: {} })).toThrow(/state/);
    // no partial leak: the refusal happens before the loop, so nothing was delivered.
    expect(c.sent).toHaveLength(0);
  });

  it('delivers a NON-authoritative frame to EVERY client when no filter is given', () => {
    const a = fakeClient('editor');
    const b = fakeClient('watch');
    const session = { clients: new Set([a, b]) } as any;
    fanOutToClients(session, { t: 'agent-log', level: 'info', text: 'hi' });
    expect(a.sent).toEqual([{ t: 'agent-log', level: 'info', text: 'hi' }]);
    expect(b.sent).toEqual([{ t: 'agent-log', level: 'info', text: 'hi' }]);
  });

  it('applies a role filter (watch-only delivery, C14) while still guarding state', () => {
    const ed = fakeClient('editor');
    const w = fakeClient('watch');
    const session = { clients: new Set([ed, w]) } as any;
    const watchOnly = (x: any) => x.role === 'watch';
    // a normal frame reaches ONLY the watcher through the filtered path…
    fanOutToClients(session, { t: 'frame', data: 'x' }, watchOnly);
    expect(w.sent).toHaveLength(1);
    expect(ed.sent).toHaveLength(0);
    // …and the state guard still fires on the SAME filtered path (no bypass).
    expect(() => fanOutToClients(session, { t: 'state' }, watchOnly)).toThrow(/state/);
  });

  it('is a no-op for an undefined session (does not throw)', () => {
    expect(() => fanOutToClients(undefined, { t: 'agent-log', text: 'x' })).not.toThrow();
  });

  it('a throwing (dead) client never breaks fan-out to the others', () => {
    const dead = { role: 'watch', send: () => { throw new Error('closed'); } } as any;
    const live = fakeClient('watch');
    const session = { clients: new Set([dead, live]) } as any;
    expect(() => fanOutToClients(session, { t: 'agent-log', text: 'x' })).not.toThrow();
    expect(live.sent).toHaveLength(1);
  });

  it('SOURCE: exactly ONE session.clients fan-out loop exists (no unguarded copies)', () => {
    const src = readFileSync(fileURLToPath(new URL('../studio/server-ext.ts', import.meta.url)), 'utf8');
    // Every relay must delegate to the single guarded helper: there is precisely ONE
    // block-body `session.clients` fan-out loop (the sending loop) in the whole module,
    // and it lives in fanOutToClients. (A separate single-statement watcher-COUNT loop
    // `for (const c of session.clients) if (...) n++` never sends, so it is not fan-out.)
    const loops = src.match(/of\s+session\.clients\)\s*\{/g) || [];
    expect(loops).toHaveLength(1);
    // The three relays that were previously unguarded now name the shared helper. Use
    // lastIndexOf so we inspect the IMPLEMENTATION, not the earlier interface declaration.
    for (const relay of ['broadcastFrame', 'broadcastAgentStream', 'broadcastAgentLog']) {
      const at = src.lastIndexOf(`${relay}(`);
      const body = src.slice(at, at + 400);
      expect(body).toContain('fanOutToClients');
    }
  });
});

// ----------------------------------------------------------------------------
// Issue #64 — session credentials are minted from ONE helper (mintSessionCredentials).
//
// The up-front path (studio/bin/studio.ts main()) and the runtime fork path
// (forkSession + the operator `fork` frame) both derive their secret from this single
// source, so a security-parameter change (token entropy/length, agent-actor format)
// can never update one path and miss the other.
// ----------------------------------------------------------------------------
describe('single-sourced session credential minting (issue #64)', () => {
  const TOKEN_RE = /^[0-9a-f]{48}$/; // 24 random bytes, hex
  const ACTOR_RE = /^agent-[0-9a-f]{12}$/; // agent-<6 random bytes, hex>

  it('mints a 24-byte hex token and an agent-<6-byte-hex> actor', () => {
    const c = mintSessionCredentials();
    expect(c.token).toMatch(TOKEN_RE);
    expect(c.agentActor).toMatch(ACTOR_RE);
  });

  it('produces a fresh (non-constant) secret on each call', () => {
    const a = mintSessionCredentials();
    const b = mintSessionCredentials();
    expect(a.token).not.toBe(b.token);
    expect(a.agentActor).not.toBe(b.agentActor);
  });

  it('the FORK path mints its token/actor in the SAME format as the helper', () => {
    const r = studio.forkSession({ from: 'baseline', agentActor: mintSessionCredentials().agentActor });
    expect(r.token).toMatch(TOKEN_RE); // fork token single-sourced through mintSessionCredentials
    expect(r.agentActor).toMatch(ACTOR_RE);
  });

  it('SOURCE: the up-front and fork paths both reference the ONE helper (no inline mint)', () => {
    const extSrc = readFileSync(fileURLToPath(new URL('../studio/server-ext.ts', import.meta.url)), 'utf8');
    const binSrc = readFileSync(fileURLToPath(new URL('../studio/bin/studio.ts', import.meta.url)), 'utf8');
    // Both paths call the shared minter…
    expect(binSrc).toContain('mintSessionCredentials');
    expect(extSrc).toContain('mintSessionCredentials');
    // …and neither reintroduces an inline duplicate of the token/actor mint.
    expect(binSrc).not.toMatch(/randomBytes\(24\)/);
    expect(binSrc).not.toMatch(/agent-\$\{randomBytes/);
    // In server-ext, the ONLY token/actor mint format lives inside mintSessionCredentials.
    expect((extSrc.match(/randomBytes\(24\)/g) || [])).toHaveLength(1);
    expect((extSrc.match(/agent-\$\{randomBytes/g) || [])).toHaveLength(1);
  });
});
