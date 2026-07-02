// test/session.test.ts — FRAMEWORK CORE: isomorphic Session split + per-session seed.
//
// These are framework-core tests (the studio half lives in test/studio-ext.test.ts,
// per the framework/tooling boundary C17). Proves the two load-bearing refactors the
// interactive studio is built on:
//   - the constructor authority/spec split: a SEEDED active spec can reshape the
//     presentation surface but NEVER widens the pinned baseline authority floor
//     (C6), and the UNSEEDED path is byte-identical to the baseline (compat pin);
//   - seed resolution over the real /ws: a first joiner can pin a checkpoint seed,
//     and a bad/escaping seed LOUD-falls back to baseline, all WITHOUT joining.
//
// Loud-skip (test-coverage policy): there is NO skip branch. If the server / ws /
// fixtures are unavailable, these tests FAIL — never a false green.
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { WebSocket } from 'ws';
import {
  readFileSync,
  mkdtempSync,
  writeFileSync,
  symlinkSync,
  rmSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join as pathJoin } from 'node:path';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { Session, isAllowed, loadSeedFixture } from '../server/session';
import { SessionHub } from '../server/hub';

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

describe('Session holds NO hub back-reference (C17 core→shell seam — issue #64)', () => {
  // The pure framework core (server/session.ts) must not carry an any-typed
  // back-reference to the studio hub: every studio consumer reaches the hub through
  // cleaner paths (the createStudioExt closure, mcp-server injection, ctx.server.hub),
  // so the field was dead, any-typed coupling that eroded the boundary and served as a
  // ready-made escape hatch nothing asserted against. These lock it removed.
  it('a constructed Session exposes no `hub` property (runtime)', () => {
    const s = new Session('no-hub', { baseSpec, fixturesDir });
    expect('hub' in s).toBe(false);
    expect((s as any).hub).toBeUndefined();
  });

  it('a getOrCreate-minted Session (the studio path) also exposes no `hub`', () => {
    const hub = new SessionHub({ baseSpec, fixturesDir });
    const s = hub.getOrCreate('via-hub');
    expect('hub' in s).toBe(false);
    expect((s as any).hub).toBeUndefined();
  });

  it('SOURCE: server/session.ts declares no `hub` field and getOrCreate passes none', () => {
    const sessionSrc = readFileSync(fileURLToPath(new URL('../server/session.ts', import.meta.url)), 'utf8');
    const hubSrc = readFileSync(fileURLToPath(new URL('../server/hub.ts', import.meta.url)), 'utf8');
    // no field declaration, no SessionOpts.hub, no `this.hub = ...` assignment.
    expect(sessionSrc).not.toMatch(/\bhub\s*[?:]?\s*:\s*any/);
    expect(sessionSrc).not.toMatch(/this\.hub\s*=/);
    // getOrCreate no longer threads `hub: this` into the Session it mints.
    expect(hubSrc).not.toMatch(/hub:\s*this/);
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

// ----------------------------------------------------------------------------
// SYMLINK-ESCAPE parity (issue #63): loadSeedFixture previously ran a LOGICAL `..`
// guard but LACKED the realpath symlink defense the static routes carried — a symlink
// planted inside the fixtures dir pointing OUTSIDE it would read arbitrary file content
// and load it as the authoritative active spec. Routing through the shared
// `containedPath` helper closes that gap. These tests drive REAL symlinks on a temp dir
// and assert BOTH directions: a contained fixture still loads; a symlink escape is
// refused. If the platform cannot make symlinks the setup FAILS loudly (no vacuous
// green — test-coverage policy).
// ----------------------------------------------------------------------------
describe('loadSeedFixture — symlink-escape defense (C5, issue #63)', () => {
  let seedDir: string;
  let secretDir: string;

  beforeAll(() => {
    seedDir = mkdtempSync(pathJoin(tmpdir(), 'sf-seed-'));
    // A legitimate, CONTAINED fixture inside the seed dir.
    writeFileSync(
      pathJoin(seedDir, 'ok.json'),
      JSON.stringify({ name: 'contained-seed', surfaces: [] }),
    );
    // A secret spec OUTSIDE the seed dir, and a symlink to it placed INSIDE the dir.
    secretDir = mkdtempSync(pathJoin(tmpdir(), 'sf-secret-'));
    writeFileSync(
      pathJoin(secretDir, 'secret.json'),
      JSON.stringify({ name: 'EXFILTRATED-OUTSIDE-SPEC', surfaces: [] }),
    );
    symlinkSync(pathJoin(secretDir, 'secret.json'), pathJoin(seedDir, 'escape.json'));
  });

  afterAll(() => {
    rmSync(seedDir, { recursive: true, force: true });
    rmSync(secretDir, { recursive: true, force: true });
  });

  it('loads a real CONTAINED fixture by its bare name', () => {
    const loaded = loadSeedFixture(seedDir, 'ok');
    expect(loaded).toBeTruthy();
    expect(loaded!.name).toBe('contained-seed');
  });

  it('REFUSES a symlink whose target escapes the fixtures dir (load-bearing defense)', () => {
    // The `escape.json` fixture EXISTS (readFileSync would succeed and return the
    // outside secret), so this is refused ONLY by the realpath symlink defense — the
    // exact protection the inline copy previously lacked. Null => LOUD baseline fallback.
    const loaded = loadSeedFixture(seedDir, 'escape');
    expect(loaded).toBeNull();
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
});
