// test/studio-wrapper.test.ts — Phase 1: isomorphic split + per-session seed.
//
// Proves the two load-bearing refactors the interactive studio is built on:
//   - the constructor authority/spec split: a SEEDED active spec can reshape the
//     presentation surface but NEVER widens the pinned baseline authority floor
//     (C6), and the UNSEEDED path is byte-identical to the baseline (compat pin);
//   - seed resolution over the real /ws: a first joiner can pin a checkpoint seed,
//     a bad/escaping seed LOUD-falls back to baseline, and list-checkpoints lists
//     the publishable fixtures (scaffolding excluded), all WITHOUT joining.
//
// Loud-skip (test-coverage policy): there is NO skip branch. If the server / ws /
// fixtures are unavailable, these tests FAIL — never a false green.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { WebSocket } from 'ws';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { Session, isAllowed, loadSeedFixture } from '../server/session';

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

describe('Session constructor — authority/spec split (C6)', () => {
  it('a hostile seedSpec reshapes spec but NEVER widens the pinned authority floor', () => {
    // The seed carries roles:{viewer:[...,'save']} — the escalation an adversary
    // would attempt: seed a preview/checkpoint whose authz table grants viewer save.
    const hostile = structuredClone(baseSpec);
    hostile.roles = {
      ...hostile.roles,
      viewer: [...(hostile.roles.viewer || []), 'save'],
    };
    const s = new Session('hostile', { baseSpec, seedSpec: hostile, fixturesDir });

    // the seed DID reshape the presentation spec...
    expect(s.spec.roles.viewer).toContain('save');
    // ...but authority is frozen from the BASELINE, so the viewer still cannot save.
    expect(isAllowed(s.authority, 'viewer', 'entity.save')).toBe(false);
    // and the editor (granted save in baseline) still can — the floor is intact.
    expect(isAllowed(s.authority, 'editor', 'entity.save')).toBe(true);
  });

  it('with no seedSpec, spec deep-equals clone(baseSpec) (backward-compat pin)', () => {
    const s = new Session('plain', { baseSpec, fixturesDir });
    expect(s.spec).toEqual(baseSpec);
    // and the spec is an OWN deep clone, not an alias of the injected baseSpec.
    expect(s.spec).not.toBe(baseSpec);
    expect(s.seedName).toBe('baseline');
  });
});

describe('loadSeedFixture — containment guard (C5)', () => {
  it('loads a real fixture by its bare name', () => {
    const loaded = loadSeedFixture(fixturesDir, 'nav-surface');
    expect(loaded).toBeTruthy();
    // the nav-surface checkpoint carries the outline surface (baseline does not).
    expect(JSON.stringify(loaded!.surfaces)).toContain('"outline"');
  });

  it('returns null for a traversal escape and for a missing fixture', () => {
    expect(loadSeedFixture(fixturesDir, '../../etc/passwd')).toBeNull();
    expect(loadSeedFixture(fixturesDir, 'nope')).toBeNull();
  });
});

describe('seed resolution over /ws (first joiner pins, loud fallback)', () => {
  it('a first joiner can pin a checkpoint seed (nav-surface) as the active spec', async () => {
    const c = await open();
    c.send({ t: 'join', session: 's-seed', actor: 'A', role: 'editor', seed: 'nav-surface' });
    const state = await waitFrame(c, (f) => f.t === 'state');
    // baseline has no outline surface; the nav-surface checkpoint does — this is the
    // observable proof the seed loaded a DIFFERENT spec than the baseline default.
    expect(JSON.stringify(state.spec.surfaces)).toContain('"outline"');
    expect(state.spec).not.toEqual(baseSpec);
    c.ws.close();
  });

  it('a bad or escaping seed LOUD-falls back to the baseline spec', async () => {
    for (const seed of ['../../etc/passwd', 'nope']) {
      const c = await open();
      c.send({
        t: 'join',
        session: `s-fallback-${seed.replace(/\W/g, '')}`,
        actor: 'A',
        role: 'editor',
        seed,
      });
      const state = await waitFrame(c, (f) => f.t === 'state');
      // fell back to baseline: no outline, and the spec deep-equals the baseline.
      expect(JSON.stringify(state.spec.surfaces)).not.toContain('"outline"');
      expect(state.spec).toEqual(baseSpec);
      c.ws.close();
    }
  });

  it('list-checkpoints (no join) lists publishable fixtures, scaffolding excluded', async () => {
    const c = await open();
    c.send({ t: 'list-checkpoints' });
    const list = await waitFrame(c, (f) => f.t === 'checkpoint-list');
    const names = list.checkpoints.map((cp: any) => cp.name);
    // 'baseline' is a publishable version of record; seed/nav-surface are scaffolding.
    expect(names).toContain('baseline');
    expect(names).not.toContain('seed');
    expect(names).not.toContain('nav-surface');
    const baseline = list.checkpoints.find((cp: any) => cp.name === 'baseline');
    expect(typeof baseline.mtime).toBe('number');
    expect(typeof baseline.bytes).toBe('number');
    expect(baseline.bytes).toBeGreaterThan(0);
    c.ws.close();
  });
});
