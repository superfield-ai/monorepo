// test/consumer-seam.test.ts — the Agent-native profiles scout seam (issue #30).
//
// Locks the shared agent-binding contract that issues #24 and #25 both depend on,
// WITHOUT asserting any real feature behaviour (that is #24/#25's coverage):
//
//   1. agent/consumer.ts declares the canonical §6.1 AbstractObservation shape —
//      state + results + diagnostics, and NO §6.2 web surface member
//      (dom/axTree/screenshot/console). #25's MCP `observe` tool adapts THIS shape.
//   2. The HeadlessConsumer stub is honest: read-shaped methods return their empty
//      value for an un-joined consumer; server-backed methods throw the loud
//      `stubNotImplemented` sentinel rather than silently succeeding (C8).
//   3. The additive chord-runtime-js/store.js `result` event seam records a denied/error
//      verdict as an observable result AND leaves the browser join-frame path
//      byte-identical (behaviour-preserving — #24 reuses store.js unchanged).
//
// Loud: no skip path. Offline, deterministic — no server, no browser.
import { describe, it, expect } from 'vitest';

import {
  HeadlessConsumer,
  emptyObservation,
  stubNotImplemented,
  type AbstractObservation,
} from '../agent/consumer';
import { Store } from '../chord-runtime-js/store.js';

// §6.2 web surface-class members a headless (non-pixel) observation MUST NOT carry.
const WEB_SURFACE_MEMBERS = ['dom', 'axTree', 'screenshot', 'console'] as const;

describe('HeadlessConsumer §6.1 observation seam (#30 scout)', () => {
  it('observe() returns the abstract §6.1 shape with no §6.2 web-surface members', () => {
    const consumer = new HeadlessConsumer({ session: 's1', actor: 'A', role: 'editor' });
    const obs: AbstractObservation = consumer.observe();

    // Exactly the three §6.1 member families.
    expect(Object.keys(obs).sort()).toEqual(['diagnostics', 'results', 'state']);
    expect(Array.isArray(obs.results)).toBe(true);
    expect(Array.isArray(obs.diagnostics)).toBe(true);
    expect(obs.state).toMatchObject({ spec: null, documents: [], presence: [] });

    // No §6.2 pixel/web attachments leak into the abstract observation.
    for (const member of WEB_SURFACE_MEMBERS) {
      expect(obs).not.toHaveProperty(member);
    }
  });

  it('emptyObservation() is the canonical empty §6.1 value', () => {
    const obs = emptyObservation();
    expect(obs.results).toEqual([]);
    expect(obs.diagnostics).toEqual([]);
    expect(obs.state.nav).toEqual({ docId: null, headingId: null });
  });

  it('un-joined enumeration/resolution are honestly empty (no fabricated surface)', () => {
    const consumer = new HeadlessConsumer();
    expect(consumer.listEntities()).toEqual([]);
    expect(consumer.listViews()).toEqual([]);
    expect(consumer.listActionsForRole()).toEqual([]);
    expect(consumer.resolve('Document.title')).toBeUndefined();
  });

  it('server-backed methods fail loudly before a join (implemented by #24), not silent success', async () => {
    // #24 replaced the stub bodies with real server-backed implementations. The
    // seam still forbids a fabricated success: an un-joined consumer's server-backed
    // methods reject loudly rather than returning a fake result. connect()/join()
    // in Node require an explicit wsUrl (no DOM/location); invoke() requires a join.
    const consumer = new HeadlessConsumer();
    await expect(consumer.connect()).rejects.toThrow(/wsUrl/i);
    await expect(consumer.join()).rejects.toThrow(/wsUrl/i);
    await expect(consumer.invoke('save')).rejects.toThrow(/connect|join/i);
    // The stub-sentinel factory is retained as the canonical "not implemented" error.
    expect(stubNotImplemented('x').message).toContain('dev-scout stub');
  });
});

// A minimal WebSocket stand-in mirroring test/store.test.ts: records sent frames,
// fires `open` on the next microtask, and lets the test push server frames in.
class FakeWS {
  url: string;
  sent: any[] = [];
  readyState = 1;
  OPEN = 1;
  private handlers: Record<string, Array<(ev: any) => void>> = {};
  constructor(url: string) {
    this.url = url;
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

describe('chord-runtime-js/store.js additive result-event seam (#30 scout)', () => {
  it('records a denied verdict as an observable result and fires a `result` event', async () => {
    const store = new Store({ WebSocketImpl: FakeWS as any, session: 's1', actor: 'A', role: 'editor' });
    await store.connect();

    const events: any[] = [];
    store.addEventListener('result', (ev: any) => events.push(ev));

    // The seam starts empty (additive, does not perturb the join path).
    expect(store.results).toEqual([]);

    // Simulate the server refusing a mutating op (C6).
    (store as any)._onMessage({
      data: JSON.stringify({ t: 'denied', op: 'spec-op', reason: "role 'viewer' lacks capability 'entity.save'" }),
    });

    expect(store.results).toHaveLength(1);
    expect(store.results[0]).toMatchObject({ t: 'denied', op: 'spec-op' });
    expect(events).toHaveLength(1);
    expect(events[0].type).toBe('result');
  });

  it('records an error verdict too, and leaves the join frame byte-identical', async () => {
    const store = new Store({ WebSocketImpl: FakeWS as any, session: 's1', actor: 'A', role: 'editor' });
    await store.connect();

    // Behaviour-preserving: the join frame is exactly the framework default (no
    // seed/token set), proving the seam did not perturb the wire path (C17).
    const sent = (store as any)._ws.sent;
    const join = sent.find((f: any) => f && f.t === 'join');
    expect(join).toEqual({ t: 'join', session: 's1', actor: 'A', role: 'editor' });

    (store as any)._onMessage({ data: JSON.stringify({ t: 'error', op: 'spec-op', reason: 'bad-spec' }) });
    expect(store.results).toEqual([{ t: 'error', op: 'spec-op', reason: 'bad-spec' }]);
  });
});
