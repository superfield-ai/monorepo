// test/registry.test.ts — Phase 1: unified session registry + frame isolation.
//
// Proves the hub-scoped read-only registry every later studio feature depends on:
//   - listSessions() shape + ordering by createdAt (unit);
//   - list-sessions over the real /ws works WITHOUT joining and reflects live state;
//   - presence (participants) vs watchers (observe-only) are separated (C14);
//   - hasFrame flips once a screencast frame has been relayed;
//   - markAgent stamps agent + label;
//   - PER-SESSION frame isolation: a frame for s1 reaches s1's watcher ONLY, never
//     a watcher in s2 (the guarantee later cross-session features rely on).
//
// Loud-skip (test-coverage policy): NO skip branch. Unavailable server/ws => FAIL.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { WebSocket } from 'ws';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { Session, SessionHub } from '../server/session';

const fixturesDir = fileURLToPath(
  new URL('../examples/markdown-editor/tests/fixtures/', import.meta.url),
);
const baseSpec = JSON.parse(readFileSync(fixturesDir + 'baseline.json', 'utf8'));

let server: any;
let wsBase: string;

beforeAll(async () => {
  server = await start({ port: 0 });
  wsBase = server.url.replace(/^http/, 'ws') + '/ws';
});

afterAll(async () => {
  if (server) await server.close();
});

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

describe('SessionHub.listSessions() — shape + ordering (unit)', () => {
  it('orders rows by createdAt and emits the SessionMeta shape', () => {
    const hub = new SessionHub({ fixturesDir });
    // insert out of creation order to prove the listing sorts, not insertion-orders.
    hub.sessions.set('later', new Session('later', { baseSpec, fixturesDir, createdAt: 200 }));
    hub.sessions.set('early', new Session('early', { baseSpec, fixturesDir, createdAt: 100 }));

    const list = hub.listSessions();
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
    const s = new Session('a', { baseSpec, fixturesDir, createdAt: 1 });
    hub.sessions.set('a', s);

    hub.markAgent('a', 'studio agent');
    expect(s.agentAttached).toBe(true);
    expect(s.label).toBe('studio agent');

    const row = hub.listSessions().find((m) => m.id === 'a');
    expect(row!.agent).toBe(true);
    expect(row!.label).toBe('studio agent');

    // no-op on an unknown session (does not throw).
    expect(() => hub.markAgent('missing')).not.toThrow();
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

    server.hub.broadcastFrame('r-frame', 'data:image/jpeg;base64,ZZZZ');

    row = (await querySessions()).find((s: any) => s.id === 'r-frame');
    expect(row.hasFrame).toBe(true);
    ed.ws.close();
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
    server.hub.broadcastFrame('iso-1', 'data:image/jpeg;base64,ISO1');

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
