// test/chord-membership.test.ts — PROD-04: one connection holds one membership.
//
// Drives the shared adversarial vector (DATA under
// chord/conformance/vectors/membership/) against the TypeScript server over real
// WebSockets. chord-server-rs drives the same data with its own Rust runner, so the
// two implementations share no code. No skip path: a missing vector or server fails.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { WebSocket } from 'ws';
import { readFileSync } from 'node:fs';

import { start } from '../server/index';

const VECTOR = JSON.parse(
  readFileSync(
    new URL('../chord/conformance/vectors/membership/single-session-membership.json', import.meta.url),
    'utf8',
  ),
);

let server: any;
let wsBase: string;

beforeAll(async () => {
  server = await start({ port: 0 });
  wsBase = server.url.replace(/^http/, 'ws') + '/ws';
});
afterAll(async () => {
  if (server) await server.close();
});

interface Conn {
  ws: WebSocket;
  frames: any[];
  cursor: number;
}

function open(): Promise<Conn> {
  const ws = new WebSocket(wsBase);
  const conn: Conn = { ws, frames: [], cursor: 0 };
  ws.on('message', (d: any) => conn.frames.push(JSON.parse(d.toString())));
  return new Promise((resolve, reject) => {
    ws.on('open', () => resolve(conn));
    ws.on('error', reject);
  });
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Take the next unread frame, waiting up to `ms`; undefined if none arrives. */
async function next(conn: Conn, ms: number): Promise<any> {
  const until = Date.now() + ms;
  while (Date.now() < until) {
    if (conn.cursor < conn.frames.length) return conn.frames[conn.cursor++];
    await sleep(10);
  }
  return undefined;
}

describe('single-session membership (PROD-04)', () => {
  it('holds one membership per connection across the shared vector', async () => {
    expect(VECTOR.steps.length).toBeGreaterThan(0);
    const conns = new Map<string, Conn>();
    const all: Array<[string, Conn]> = [];
    for (const [index, step] of VECTOR.steps.entries()) {
      let conn = conns.get(step.conn);
      if (!conn) {
        conn = await open();
        conns.set(step.conn, conn);
        all.push([step.conn, conn]);
      }
      if (step.close) {
        const closed = new Promise((r) => conn!.ws.once('close', r));
        conn.ws.close();
        await closed;
        await sleep(50);
        conns.delete(step.conn);
      } else {
        conn.ws.send(JSON.stringify(step.send));
      }
      for (const [who, frames] of Object.entries<any[]>(step.expect)) {
        const target = conns.get(who)!;
        for (const want of frames) {
          const got = await next(target, 3000);
          expect(got, `step ${index}: ${who} received no frame, wanted ${JSON.stringify(want)}`).toBeDefined();
          expect(got.t, `step ${index}: ${who}`).toBe('state');
          expect(got.session, `step ${index}: ${who}`).toBe(want.session);
          expect(got.presence, `step ${index}: ${who}`).toEqual(want.presence);
        }
      }
    }
    await sleep(300);
    for (const [who, conn] of all) {
      expect(conn.frames.slice(conn.cursor), `${who} received an unexpected extra frame`).toEqual([]);
      conn.ws.close();
    }
  });

  it('a final leave racing a join leaves the joiner in the registered session', async () => {
    for (let round = 0; round < 25; round++) {
      const session = `race-${round}`;
      const first = await open();
      first.ws.send(JSON.stringify({ t: 'join', session, actor: 'first', role: 'editor' }));
      await next(first, 3000);
      const joiner = await open();
      first.ws.close();
      joiner.ws.send(JSON.stringify({ t: 'join', session, actor: 'joiner', role: 'editor' }));
      const own = await next(joiner, 3000);
      expect(own.session).toBe(session);
      const late = await open();
      late.ws.send(JSON.stringify({ t: 'join', session, actor: 'late', role: 'editor' }));
      const seen = await next(late, 3000);
      expect(seen.presence, `round ${round}`).toContain('joiner');
      joiner.ws.close();
      late.ws.close();
    }
  });
});
