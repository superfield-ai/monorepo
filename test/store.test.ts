// test/store.test.ts — the in-browser shared-state client's JOIN frame (protocol §8.1).
//
// Phase 6a wires the two framework wire fields the isomorphic session model needs onto
// the store's `join`: an optional `seed` (the version-of-record fixture that seeds a
// session's active spec) and an optional `token` (the per-session secret that keeps a
// privileged role from being downgraded to `watch`, §10). This proves the store emits
// them ONLY when set, so an un-tokened / unseeded join stays byte-identical to the
// framework default (non-breaking, C17: `seed`/`token` are framework wire fields).
//
// Driven with a fake WebSocket (offline, deterministic — no server, no browser). Loud:
// there is no skip path; a store that fails to emit the join frame FAILS the test.
import { describe, it, expect } from 'vitest';
import { Store } from '../fabric/store.js';

// A minimal WebSocket stand-in: records every sent (JSON) frame and fires `open` on the
// next microtask so `store.connect()` resolves. Every instance registers itself so the
// test can read the frame the store sent through it.
const created: FakeWS[] = [];
class FakeWS {
  url: string;
  sent: any[] = [];
  readyState = 1;
  OPEN = 1;
  private handlers: Record<string, Array<(ev: any) => void>> = {};
  constructor(url: string) {
    this.url = url;
    created.push(this);
    queueMicrotask(() => this.emit('open', {}));
  }
  addEventListener(type: string, cb: (ev: any) => void): void {
    (this.handlers[type] ||= []).push(cb);
  }
  emit(type: string, ev: any): void {
    for (const cb of this.handlers[type] || []) cb(ev);
  }
  send(data: string): void {
    this.sent.push(JSON.parse(data));
  }
  close(): void {}
}

/** Connect a Store over a fresh FakeWS and return the single join frame it sent. */
async function joinFrameFor(opts: Record<string, any>): Promise<any> {
  const store = new Store({ WebSocketImpl: FakeWS as any, ...opts });
  const online = await store.connect();
  expect(online).toBe(true); // the fake always "opens", so connect must report online
  const ws = created[created.length - 1];
  const joins = ws.sent.filter((f) => f && f.t === 'join');
  expect(joins).toHaveLength(1); // exactly one join per connect
  return joins[0];
}

describe('Store join frame — seed + token wire fields (§5/§10)', () => {
  it('carries seed AND token when both are set', async () => {
    const frame = await joinFrameFor({
      session: 's1',
      actor: 'you',
      role: 'operator',
      seedRef: 'v2',
      token: 'secret-tok',
    });
    expect(frame).toMatchObject({
      t: 'join',
      session: 's1',
      actor: 'you',
      role: 'operator',
      seed: 'v2',
      token: 'secret-tok',
    });
  });

  it('carries seed only (unseeded token omitted, not sent as empty)', async () => {
    const frame = await joinFrameFor({ session: 's', actor: 'a', role: 'viewer', seedRef: 'checkpoint-3' });
    expect(frame.seed).toBe('checkpoint-3');
    expect('token' in frame).toBe(false);
  });

  it('carries token only (seed omitted)', async () => {
    const frame = await joinFrameFor({ session: 's', actor: 'a', role: 'editor', token: 'T' });
    expect(frame.token).toBe('T');
    expect('seed' in frame).toBe(false);
  });

  it('is byte-identical to the framework default when neither is set', async () => {
    const frame = await joinFrameFor({ session: 's', actor: 'a', role: 'editor' });
    // No stray seed/token keys — the un-tokened, unseeded default path is unchanged.
    expect(frame).toEqual({ t: 'join', session: 's', actor: 'a', role: 'editor' });
  });

  it('treats empty-string seed/token as unset (never sends blanks)', async () => {
    const frame = await joinFrameFor({ session: 's', actor: 'a', role: 'editor', seedRef: '', token: '' });
    expect('seed' in frame).toBe(false);
    expect('token' in frame).toBe(false);
  });

  // Issue #8 scout — the runtime-forked seeded session join seam (#6). A fork is a NEW
  // session (server-ext forkSession) that the operator client joins with the checkpoint
  // as `seed` AND the freshly minted per-session `token`. This pins the exact join frame
  // #6 implements against: seed=<checkpoint> + operator token, carried by the SAME store
  // join path — no new client transport.
  it('carries a runtime-forked session join: seed=<checkpoint> + operator token (#6 seam)', async () => {
    const frame = await joinFrameFor({
      session: 'studio--fork-abcd',
      actor: 'you',
      role: 'operator',
      seedRef: 'v2', // the checkpoint the fork was seeded from
      token: 'forked-session-token',
    });
    expect(frame).toMatchObject({
      t: 'join',
      session: 'studio--fork-abcd',
      actor: 'you',
      role: 'operator',
      seed: 'v2',
      token: 'forked-session-token',
    });
  });
});
