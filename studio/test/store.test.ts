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
import { describe, it, expect, vi } from 'vitest';
import { Store } from '../chord-runtime-js/store.js';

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

  // frames.md §4.1.1: with an app-signed ticket the server binds the ticket's role, so the
  // client sends the ticket and names no role of its own.
  it('carries the join ticket and no role when a ticket is set', async () => {
    const frame = await joinFrameFor({ session: 's', actor: 'a', role: 'editor', ticket: 'abc.def' });
    expect(frame).toEqual({ t: 'join', session: 's', actor: 'a', ticket: 'abc.def' });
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

// C11 offline / read-only WRITE-REFUSAL (docs/protocol.md §8 / docs/prd.md §9).
//
// Restores, at the store level, the executed coverage `test/offline-readonly.test.ts`
// carried before it was deleted (issue #74, commit b8ffd73) along with the retired Lit
// client. That deleted spec drove sendDocOp/sendSpecOp's refusal path through a REAL
// browser + REAL server via vamp/harness.ts; four of its five assertions exercised only
// this framework-neutral module (store.js:299-335), which issue #74 relocated
// byte-identical — only its final assertion touched a Lit-rendered primitive and was
// legitimately dropped with the Lit client. Every other harness actor in this repo
// connects ONLINE, so without this spec `store.readOnly` is never true anywhere and the
// refusal path (sendDocOp/sendSpecOp -> _warnOffline -> return false) has ZERO executed
// coverage — a regression that silently ACCEPTED an offline write would keep every other
// test green.
//
// Driven with the same FakeWS used above (offline from the test harness's own network,
// deterministic, no server/browser). "GO OFFLINE" is the FakeWS-level equivalent of the
// deleted test's `context.setOffline(true)` + forced socket close: emitting the fake
// socket's `close` event drives the SHIPPED close handler (store.js:135-140) exactly as
// a real dropped connection would. "NO WIRE FRAME" — the deleted test's authoritative
// online-peer-never-observes-the-write assertion — becomes, at this level, "no frame is
// ever handed to the (fake) socket while read-only": with no store-to-server, there is
// no way for any peer to observe a write that was never sent, so asserting zero new sent
// frames is the direct, load-bearing equivalent of that peer-side assertion, not a
// weakening of it. Loud: no skip/modifier branch below.
describe('C11 offline / read-only write-refusal (chord-runtime-js/store.js, executed)', () => {
  it('ONLINE sanity: sendDocOp is accepted and the frame is actually sent over the wire', async () => {
    const store = new Store({ WebSocketImpl: FakeWS as any, session: 'c11', actor: 'A', role: 'editor' });
    const online = await store.connect();
    expect(online).toBe(true);
    expect(store.readOnly).toBe(false); // not read-only while genuinely connected

    const ws = created[created.length - 1];
    const before = ws.sent.length;
    const sent = store.sendDocOp('d1', { title: 'ONLINE_WRITE_C11' });
    expect(sent).toBe(true); // online write ACCEPTED (contrast with the offline refusal below)
    expect(ws.sent.length).toBe(before + 1);
    expect(ws.sent[ws.sent.length - 1]).toMatchObject({ t: 'doc-op', docId: 'd1' });
  });

  it('GO OFFLINE: a forced socket close flips the SHIPPED store to online=false / readOnly=true', async () => {
    const store = new Store({ WebSocketImpl: FakeWS as any, session: 'c11', actor: 'A', role: 'editor' });
    await store.connect();
    expect(store.online).toBe(true);

    const ws = created[created.length - 1];
    ws.emit('close', {}); // FakeWS-level equivalent of setOffline(true) + a dropped socket

    expect(store.online).toBe(false);
    expect(store.readOnly).toBe(true);
  });

  it('REFUSAL: offline sendDocOp AND sendSpecOp return false, warn C11, and send NO wire frame', async () => {
    const store = new Store({ WebSocketImpl: FakeWS as any, session: 'c11', actor: 'A', role: 'editor' });
    await store.connect();
    const ws = created[created.length - 1];
    ws.emit('close', {});
    expect(store.readOnly).toBe(true);

    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const before = ws.sent.length;

    const docOpResult = store.sendDocOp('d1', { title: 'OFFLINE_WRITE_C11_MUST_BE_REFUSED' });
    expect(docOpResult).toBe(false); // C11: offline doc-op REFUSED

    const specOpResult = store.sendSpecOp({ name: 'offline-spec-op-must-be-refused', runtimeVersion: '1' });
    expect(specOpResult).toBe(false); // C11: offline spec-op REFUSED

    // NO WIRE FRAME: nothing new was handed to the socket while read-only. Since a peer
    // can only ever observe a write the server broadcasts, and the server can only
    // broadcast a frame the client actually sent, this is the direct equivalent of the
    // deleted browser test's "the still-online peer never observes the refused write".
    expect(ws.sent.length).toBe(before);

    // The _warnOffline refusal (store.js:331-335) fires for BOTH ops.
    const warnings = warnSpy.mock.calls.map((args) => args.join(' '));
    expect(warnings.some((t) => /doc-op refused: offline\/read-only \(C11/.test(t))).toBe(true);
    expect(warnings.some((t) => /spec-op refused: offline\/read-only \(C11/.test(t))).toBe(true);
    warnSpy.mockRestore();
  });
});
