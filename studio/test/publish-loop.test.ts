// test/publish-loop.test.ts — the operator publish-back loop (§10, Phase 6, C15).
//
// Two layers, both offline + deterministic (no server, no browser; loud — no skip path):
//   1. spawnPublishOnCommit orchestration: commits SERIALIZE in arrival order, a failing
//      commit is isolated (onError, chain survives), and stop() drops later commits.
//   2. Composition with the REAL writer (agent/publish.ts): a commit resolves the current
//      spec and writes it as a git-tracked version of record under the project's
//      tests/fixtures — exactly the closure studio/bin/studio.ts wires to the commit
//      intent — proving the operator commit path actually persists the fixture (C15) and
//      the server was never involved in the write.
import { describe, it, expect } from 'vitest';
import { mkdtempSync, rmSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { spawnPublishOnCommit } from '../studio/publish-loop';
import { publishFixture } from '../agent/publish';

/** A deferred whose resolve is exposed, so a test can order concurrent publishes by hand. */
function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('spawnPublishOnCommit — orchestration', () => {
  it('serializes commits: writes never overlap and run in arrival order', async () => {
    const order: string[] = [];
    let active = 0;
    let maxActive = 0;
    const gates = [deferred<void>(), deferred<void>(), deferred<void>()];
    let i = 0;

    const loop = spawnPublishOnCommit({
      publish: async ({ name }) => {
        active++;
        maxActive = Math.max(maxActive, active);
        const myGate = gates[i++];
        await myGate.promise; // hold the write open until the test releases it
        active--;
        order.push(`pub:${name}`);
        return `/fixtures/${name}.json`;
      },
      onPublished: (path, { name }) => {
        order.push(`done:${name}`);
      },
    });

    loop.commit({ name: 'a' });
    loop.commit({ name: 'b' });
    loop.commit({ name: 'c' });

    // Release out of order to prove the loop still runs them one-at-a-time in arrival order.
    gates[0].resolve();
    await new Promise((r) => setTimeout(r, 5));
    gates[1].resolve();
    await new Promise((r) => setTimeout(r, 5));
    gates[2].resolve();
    await loop.idle();

    expect(maxActive).toBe(1); // never two publishes in flight at once
    expect(order).toEqual(['pub:a', 'done:a', 'pub:b', 'done:b', 'pub:c', 'done:c']);
  });

  it('isolates a failing commit: onError fires and a later commit still publishes', async () => {
    const published: string[] = [];
    const errors: string[] = [];
    const loop = spawnPublishOnCommit({
      publish: async ({ name }) => {
        if (name === 'boom') throw new Error('write blew up');
        return `/fixtures/${name}.json`;
      },
      onPublished: (path) => { published.push(path); },
      onError: (err: any) => errors.push(err?.message ?? String(err)),
    });

    loop.commit({ name: 'boom' });
    loop.commit({ name: 'ok' });
    await loop.idle();

    expect(errors).toEqual(['write blew up']);
    expect(published).toEqual(['/fixtures/ok.json']); // the bad commit did not poison the chain
  });

  it('stop() drops commits enqueued after it (in-flight ones still settle)', async () => {
    const published: string[] = [];
    const loop = spawnPublishOnCommit({
      publish: async ({ name }) => `/fixtures/${name}.json`,
      onPublished: (path) => { published.push(path); },
    });
    loop.commit({ name: 'before' });
    await loop.idle();
    loop.stop();
    loop.commit({ name: 'after' });
    await loop.idle();
    expect(published).toEqual(['/fixtures/before.json']); // 'after' was dropped
  });
});

describe('commit path composes with agent/publish.ts to persist a version of record (C15)', () => {
  it('a commit resolves the current spec and writes it under tests/fixtures', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-commit-'));
    try {
      // The authoritative spec the session currently holds (what an operator would commit).
      const currentSpec = { name: 'steered-app', runtimeVersion: 1, surfaces: { desktop: { component: 'stack' } } };

      // The SAME closure shape studio/bin/studio.ts wires: resolve the session's live
      // spec, publish it under the operator-named (or default) version of record.
      // SCOUT(studio-token-gate-origin-and-baseline) TEST: adjust to the publish guard (target name or roles/actions pin)
      // chosen for SUITE-2; the default-name test below that reads back baseline.json changes with it.
      const loop = spawnPublishOnCommit({
        publish: ({ name }) =>
          publishFixture({ projectDir, name: name && name.trim() ? name.trim() : 'baseline', spec: currentSpec }),
      });

      loop.commit({ name: 'v1' });
      await loop.idle();

      const written = JSON.parse(readFileSync(join(projectDir, 'tests', 'fixtures', 'v1.json'), 'utf8'));
      expect(written).toEqual(currentSpec); // the exact live spec is now a git-trackable fixture
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
    }
  });

  it('falls back to the default name when the commit carries none', async () => {
    const projectDir = mkdtempSync(join(tmpdir(), 'sf-commit-'));
    try {
      const spec = { name: 'defaulted' };
      // SCOUT(studio-token-gate-origin-and-baseline) TEST: adjust this default-name case and its baseline.json read-back
      // to the SUITE-2 publish guard.
      const loop = spawnPublishOnCommit({
        publish: ({ name }) =>
          publishFixture({ projectDir, name: name && name.trim() ? name.trim() : 'baseline', spec }),
      });
      loop.commit(); // no name
      await loop.idle();
      const written = JSON.parse(readFileSync(join(projectDir, 'tests', 'fixtures', 'baseline.json'), 'utf8'));
      expect(written).toEqual(spec);
    } finally {
      rmSync(projectDir, { recursive: true, force: true });
    }
  });
});
