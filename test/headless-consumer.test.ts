// test/headless-consumer.test.ts — the headless agent-consumer profile (issue #24).
//
// Behaviour-executing suite for agent/consumer.ts HeadlessConsumer against the REAL
// server core over /ws (docs/protocol.md §13). No browser, no DOM — the whole point
// of the profile: an agent binds the spec directly (entities/actions/roles/state)
// and emits the §6.1 abstract observation. Mirrors the test/server.test.ts pattern:
// an ephemeral-port `start()` boot and real ws clients.
//
// Loud-skip: there is NO skip path. If the server cannot bind, the ws client cannot
// connect, or an authoritative verdict never arrives, these tests FAIL (they reject
// on timeout) — they never silently pass. Deterministic and offline (SF_LLM_PROVIDER
// =off, set in vitest.config.js): the consumer speaks only the framework §5 wire.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { readFile } from 'node:fs/promises';
import { WebSocket } from 'ws';

import { start } from '../server/index';
import { createStudioExt } from '../studio/server-ext';
import { HeadlessConsumer, type AbstractObservation } from '../agent/consumer';

let server: any;
let wsUrl: string;
let baseline: any;

beforeAll(async () => {
  server = await start({ port: 0 });
  wsUrl = server.url.replace(/^http/, 'ws') + '/ws';
  baseline = JSON.parse(
    (
      await readFile(
        new URL('../examples/markdown-editor/tests/fixtures/baseline.json', import.meta.url),
      )
    ).toString(),
  );
});

afterAll(async () => {
  if (server) await server.close();
});

// §6.2 web surface-class members a headless (non-pixel) observation MUST NOT carry.
const WEB_SURFACE_MEMBERS = ['dom', 'axTree', 'screenshot', 'console'] as const;

/** A raw ws client that can inject a framework frame (a "second actor" over /ws). */
function rawClient(): Promise<{ send: (o: any) => void; close: () => void }> {
  const ws = new WebSocket(wsUrl);
  return new Promise((resolve, reject) => {
    ws.on('open', () =>
      resolve({ send: (o: any) => ws.send(JSON.stringify(o)), close: () => ws.close() }),
    );
    ws.on('error', reject);
  });
}

/** Poll `read()` until `pred` matches (or time out -> FAIL, never silently pass). */
async function pollUntil<T>(
  read: () => T,
  pred: (v: T) => boolean,
  { timeout = 5000, interval = 20 }: { timeout?: number; interval?: number } = {},
): Promise<T> {
  const startT = Date.now();
  while (Date.now() - startT < timeout) {
    const v = read();
    if (pred(v)) return v;
    await new Promise((r) => setTimeout(r, interval));
  }
  throw new Error('pollUntil timed out; last value: ' + JSON.stringify(read()));
}

describe('HeadlessConsumer — spec-bound headless client (§13)', () => {
  it('AC1: resolves a spec bind path to the seeded value with NO DOM', async () => {
    const consumer = new HeadlessConsumer({ session: 's-bind', actor: 'A', role: 'editor', wsUrl });
    await consumer.connect();
    try {
      // Document.title resolves against authoritative session state — no browser,
      // no DOM — to the deterministically-seeded document (seed.json d1).
      expect(consumer.resolve('Document.title')).toBe('Project Charter');
      // A missing binding is honestly unresolved (the runtime would diagnose it).
      expect(consumer.resolve('Document.nonesuch')).toBeUndefined();
    } finally {
      await consumer.close();
    }
  });

  it('AC2: enumerates the role-granted action and invoke() effect is proven by an observed state transition', async () => {
    const consumer = new HeadlessConsumer({ session: 's-invoke', actor: 'A', role: 'editor', wsUrl });
    await consumer.connect();
    try {
      // The editor role is granted exactly the baseline `save` action (steer/publish
      // are not in roles.editor; editor/docList are views, not actions).
      expect(consumer.listActionsForRole()).toEqual([
        { name: 'save', capability: 'entity.save' },
      ]);

      // Pre-state: the seeded title.
      const before = (consumer.observe().state.documents as any[]).find((d) => d.id === 'd1');
      expect(before.title).toBe('Project Charter');

      // Invoke the granted action. The verdict is derived from the authoritative
      // response; the EFFECT is proven below by the observed state transition, not
      // by this call returning.
      const verdict = await consumer.invoke('save', { docId: 'd1', patch: { title: 'Renamed by headless agent' } });
      expect(verdict.t).toBe('applied');

      const after = await pollUntil(
        () => (consumer.observe().state.documents as any[]).find((d) => d.id === 'd1'),
        (d) => !!d && d.title === 'Renamed by headless agent',
      );
      expect(after.title).toBe('Renamed by headless agent');
    } finally {
      await consumer.close();
    }
  });

  it('AC3: role downgrade and denial — an unprivileged join gets identical server-side denial semantics', async () => {
    const consumer = new HeadlessConsumer({ session: 's-deny', actor: 'V', role: 'viewer', wsUrl });
    await consumer.connect();
    try {
      // A viewer is granted no mutating action by the baseline policy.
      expect(consumer.listActionsForRole()).toEqual([]);

      const before = (consumer.observe().state.documents as any[]).find((d) => d.id === 'd1');
      const beforeTitle = before.title;

      // A mutating invoke is DENIED server-side (C6), identically to the browser
      // client — the verdict is a denial, not a fabricated success.
      const verdict = await consumer.invoke('save', { docId: 'd1', patch: { title: 'hijacked-by-viewer' } });
      expect(verdict.t).toBe('denied');
      expect(String(verdict.reason)).toMatch(/viewer/);

      // The denial is observable in the §6.1 results surface (not just a console warn).
      const obs = consumer.observe();
      expect(obs.results.some((r) => r.t === 'denied')).toBe(true);

      // Local state is UNCHANGED: no state transition was broadcast for the denied op.
      const after = (obs.state.documents as any[]).find((d) => d.id === 'd1');
      expect(after.title).toBe(beforeTitle);
      expect(after.title).not.toBe('hijacked-by-viewer');
    } finally {
      await consumer.close();
    }
  });

  it('AC4: observe() returns the §6.1 abstract shape with NO §6.2 web-surface members', async () => {
    const consumer = new HeadlessConsumer({ session: 's-observe', actor: 'A', role: 'editor', wsUrl });
    await consumer.connect();
    try {
      const obs: AbstractObservation = consumer.observe();

      // Exactly the three §6.1 member families.
      expect(Object.keys(obs).sort()).toEqual(['diagnostics', 'results', 'state']);
      expect(Array.isArray(obs.results)).toBe(true);
      expect(Array.isArray(obs.diagnostics)).toBe(true);

      // The state snapshot mirrors the authoritative frame (spec + docs + nav + presence).
      expect(obs.state.spec).toBeTruthy();
      expect(obs.state.spec!.name).toBe('collab-markdown');
      expect(Array.isArray(obs.state.documents)).toBe(true);
      expect(obs.state.documents.length).toBeGreaterThan(0);
      expect(obs.state.presence).toContain('A');

      // Diagnostics come from the SAME isomorphic validator the runtime self-heals
      // with; the baseline spec is valid, so there are none.
      expect(obs.diagnostics).toEqual([]);

      // No §6.2 pixel/web attachments leak into the abstract observation.
      for (const member of WEB_SURFACE_MEMBERS) {
        expect(obs).not.toHaveProperty(member);
        expect(obs.state).not.toHaveProperty(member);
      }
    } finally {
      await consumer.close();
    }
  });

  it('AC5: cross-actor surface — a second actor\'s spec-op makes a new entity/action enumerable WITHOUT reconnecting', async () => {
    const session = 's-cross-actor';
    const consumer = new HeadlessConsumer({ session, actor: 'A', role: 'editor', wsUrl });
    await consumer.connect();
    const b = await rawClient();
    try {
      // Before: only the baseline surface is enumerable.
      expect(consumer.listEntities()).toEqual(['Document']);
      expect(consumer.listActionsForRole().map((a) => a.name)).toEqual(['save']);

      // A SECOND actor (editor) reshapes the application via a spec-op: a new entity
      // and a new action granted to the editor role.
      const reshaped = JSON.parse(JSON.stringify(baseline));
      reshaped.name = 'cross-actor-surface';
      reshaped.entities.push({
        name: 'Note',
        fields: [
          { name: 'id', type: 'id' },
          { name: 'text', type: 'text' },
        ],
      });
      reshaped.actions.push({ name: 'archive', capability: 'entity.save', entity: 'Note' });
      reshaped.roles.editor = [...reshaped.roles.editor, 'archive'];
      b.send({ t: 'join', session, actor: 'B', role: 'editor' });
      b.send({ t: 'spec-op', session, spec: reshaped });

      // The headless consumer sees the new surface via the authoritative broadcast —
      // no reconnect, no re-join.
      await pollUntil(
        () => consumer.observe().state.spec,
        (spec: any) => spec && spec.name === 'cross-actor-surface',
      );
      expect(consumer.listEntities()).toContain('Note');
      const actionNames = consumer.listActionsForRole().map((a) => a.name).sort();
      expect(actionNames).toEqual(['archive', 'save']);
    } finally {
      b.close();
      await consumer.close();
    }
  });
});

// ----------------------------------------------------------------------------
// AC6 (issue #45): token-downgrade denial parity for the REAL HeadlessConsumer.
//
// The AC1-AC5 suite above boots start({port:0}) with NO configure, so no studio
// extension composes and the §10 token-downgrade authority path
// (studio/server-ext.ts beforeJoin: a tokenless PRIVILEGED claim on a TOKENED
// session is downgraded to `watch`) is never armed for the headless profile.
// AC3 there proves only the framework-core role floor (a native viewer is granted
// no mutating action) — NOT parity at the token-downgrade layer.
//
// This suite arms that path exactly as the browser client hits it: start({configure})
// composes createStudioExt(hub) and registers a per-session token BEFORE the socket
// listens (§10), so the gate is live for the first connection. It then drives a REAL
// HeadlessConsumer (agent/consumer.ts) — not a raw ws client — presenting a privileged
// `editor` claim with NO token, and asserts the server downgraded it to `watch`:
// its offered surface is empty and its mutating invoke is DENIED, with the denial
// observed via authoritative state (results buffer + unchanged document), not silently.
//
// Loud-skip: there is NO skip path. The server boot, the ws join, and every
// authoritative verdict either arrive or the test FAILS on timeout — it never
// silently passes. Offline + deterministic (SF_LLM_PROVIDER=off).
// ----------------------------------------------------------------------------
describe('HeadlessConsumer — §10 token-downgrade denial parity (start configure)', () => {
  const TOKEN = 'HL-DOWNGRADE-SECRET';
  const SESSION = 's-token-downgrade';
  let cfgServer: any;
  let cfgWsUrl: string;

  beforeAll(async () => {
    // The studio extension composes and registers the session token INSIDE configure,
    // so beforeJoin's auth gate is armed before the socket accepts the first join.
    cfgServer = await start({
      port: 0,
      configure: (hub: any) => {
        const ext = createStudioExt(hub);
        hub.use(ext);
        ext.registerToken(SESSION, TOKEN);
      },
    });
    cfgWsUrl = cfgServer.url.replace(/^http/, 'ws') + '/ws';
  });

  afterAll(async () => {
    if (cfgServer) await cfgServer.close();
  });

  it('token-downgrade: a tokenless privileged HeadlessConsumer is downgraded to watch and its mutating invoke is DENIED', async () => {
    // Control: the SAME privileged `editor` claim WITH the valid token keeps its role,
    // proving the session's editor role IS token-gated-privileged (so the tokenless
    // [] / denial below is the §10 downgrade, not a vacuously unprivileged role).
    const authed = new HeadlessConsumer({
      session: SESSION,
      actor: 'AUTHED',
      role: 'editor',
      wsUrl: cfgWsUrl,
      token: TOKEN,
    });
    await authed.connect();
    try {
      expect(authed.observe().state.presence).toContain('AUTHED');
      expect(authed.listActionsForRole()).toEqual([{ name: 'save', capability: 'entity.save' }]);
    } finally {
      await authed.close();
    }

    // The subject: a privileged `editor` claim with NO token on the tokened session.
    const consumer = new HeadlessConsumer({
      session: SESSION,
      actor: 'TOKENLESS',
      role: 'editor',
      wsUrl: cfgWsUrl,
      // no token
    });
    await consumer.connect();
    try {
      // Downgraded to `watch` server-side (beforeJoin), so it is EXCLUDED from the
      // authoritative presence roster (C14) — the derived effective role is watch.
      const obs0 = consumer.observe();
      expect(obs0.state.presence).not.toContain('TOKENLESS');
      expect(consumer.effectiveRole()).toBe('watch');
      // Its offered surface is empty — a watcher is granted no mutating action, unlike
      // the authed editor above which enumerates `save`. This is the token-downgrade
      // parity AC3 could not assert (its native viewer path never arms this gate).
      expect(consumer.listActionsForRole()).toEqual([]);

      // Pre-state: the seeded title (each fresh session seeds from the baseline).
      const before = (obs0.state.documents as any[]).find((d) => d.id === 'd1');
      const beforeTitle = before.title;
      expect(beforeTitle).toBe('Project Charter');

      // A mutating invoke is DENIED server-side (C6) — identical denial semantics to
      // the browser client that presents the same tokenless privileged claim.
      const verdict = await consumer.invoke('save', {
        docId: 'd1',
        patch: { title: 'hijacked-by-downgraded-editor' },
      });
      expect(verdict.t).toBe('denied');

      // The denial is OBSERVABLE in the §6.1 results surface (not a silent console warn).
      const obs = consumer.observe();
      expect(obs.results.some((r) => r.t === 'denied')).toBe(true);

      // Authoritative document state is UNCHANGED: no state transition was broadcast
      // for the denied op — the downgrade denied the write, it did not fabricate one.
      const after = (obs.state.documents as any[]).find((d) => d.id === 'd1');
      expect(after.title).toBe(beforeTitle);
      expect(after.title).not.toBe('hijacked-by-downgraded-editor');
    } finally {
      await consumer.close();
    }
  });
});
