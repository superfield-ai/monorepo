// test/tasks.test.ts — STUDIO TOOLING: multi-session manifest + concurrency pool
// (CONTRACTS §10 `--tasks`/`--concurrency`, Phase 5a). These are PURE unit tests: no
// server, no browser. They pin the manifest contract (three accepted shapes; loud on
// malformed input — never a silent zero-task run) and the bounded pool's guarantees
// (order preserved, concurrency capped, one failure never aborts the batch).
//
// Loud-skip (test-coverage policy): no skip branch — a bad manifest is asserted to
// THROW, so a typo cannot degrade to a false green.
import { describe, it, expect } from 'vitest';
import {
  parseManifestText,
  normalizeTasks,
  parseManifest,
  mapWithConcurrency,
} from '../studio/tasks';

const DEFAULTS = {
  idBase: 'studio',
  publish: true,
  publishName: 'baseline',
  baseDir: '/repo/examples/markdown-editor',
};

describe('parseManifestText — accepted shapes', () => {
  it('parses a JSON array', () => {
    const rows = parseManifestText('[{"prompt":"a"},{"prompt":"b"}]');
    expect(rows.map((r) => r.prompt)).toEqual(['a', 'b']);
  });

  it('parses an object with a `tasks` array', () => {
    const rows = parseManifestText('{"tasks":[{"prompt":"a"}]}');
    expect(rows).toHaveLength(1);
    expect(rows[0].prompt).toBe('a');
  });

  it('parses JSONL (one object per line, blank lines ignored)', () => {
    const rows = parseManifestText('{"prompt":"a"}\n\n{"prompt":"b"}\n');
    expect(rows.map((r) => r.prompt)).toEqual(['a', 'b']);
  });

  it('tolerates array framing + trailing commas (pretty-printed one-per-line)', () => {
    const rows = parseManifestText('[\n  {"prompt":"a"},\n  {"prompt":"b"}\n]');
    expect(rows.map((r) => r.prompt)).toEqual(['a', 'b']);
  });

  it('throws LOUD on empty input', () => {
    expect(() => parseManifestText('   ')).toThrow(/empty/);
  });

  it('throws LOUD on a JSON object that is neither an array nor has `tasks`', () => {
    expect(() => parseManifestText('{"prompt":"a"}')).toThrow(/array or an object with a `tasks`/);
  });

  it('throws LOUD on a malformed JSONL line', () => {
    expect(() => parseManifestText('{"prompt":"a"}\n{not json}')).toThrow(/line 2 is not valid JSON/);
  });
});

describe('normalizeTasks — defaults, ids, validation', () => {
  it('fills defaults and assigns stable `${idBase}-${n}` ids', () => {
    const tasks = normalizeTasks([{ prompt: 'a' }, { prompt: 'b' }], DEFAULTS);
    expect(tasks).toHaveLength(2);
    expect(tasks[0]).toMatchObject({
      id: 'studio-1',
      label: 'studio-1',
      prompt: 'a',
      publish: true,
      publishName: 'baseline',
    });
    expect(tasks[1].id).toBe('studio-2');
  });

  it('honors explicit id/label and per-task publish overrides', () => {
    const tasks = normalizeTasks(
      [{ id: 'blog', label: 'Blog editor', prompt: 'a', publish: false, publishName: 'blog-v1' }],
      DEFAULTS,
    );
    expect(tasks[0]).toMatchObject({
      id: 'blog',
      label: 'Blog editor',
      publish: false,
      publishName: 'blog-v1',
    });
  });

  it('resolves a relative promptFile against the manifest dir; keeps absolute as-is', () => {
    const tasks = normalizeTasks(
      [{ promptFile: 'prompts/one.md' }, { promptFile: '/abs/two.md' }],
      DEFAULTS,
    );
    expect(tasks[0].promptFile).toBe('/repo/examples/markdown-editor/prompts/one.md');
    expect(tasks[0].prompt).toBeUndefined();
    expect(tasks[1].promptFile).toBe('/abs/two.md');
  });

  it('throws LOUD when a task has neither prompt nor promptFile', () => {
    expect(() => normalizeTasks([{ label: 'x' }], DEFAULTS)).toThrow(/needs a `prompt` or `promptFile`/);
  });

  it('throws LOUD when a task sets BOTH prompt and promptFile', () => {
    expect(() => normalizeTasks([{ prompt: 'a', promptFile: 'b.md' }], DEFAULTS)).toThrow(/BOTH/);
  });

  it('throws LOUD on a duplicate session id', () => {
    expect(() =>
      normalizeTasks([{ id: 'dup', prompt: 'a' }, { id: 'dup', prompt: 'b' }], DEFAULTS),
    ).toThrow(/duplicate task id 'dup'/);
  });

  it('throws LOUD on an empty manifest', () => {
    expect(() => normalizeTasks([], DEFAULTS)).toThrow(/no tasks/);
  });

  it('parseManifest composes parse + normalize', () => {
    const tasks = parseManifest('[{"prompt":"a"},{"prompt":"b"}]', DEFAULTS);
    expect(tasks.map((t) => t.id)).toEqual(['studio-1', 'studio-2']);
  });
});

describe('mapWithConcurrency — bounded pool', () => {
  it('preserves input order in the result array', async () => {
    const out = await mapWithConcurrency([1, 2, 3, 4], 2, async (n) => n * 10);
    expect(out.map((r) => (r.status === 'fulfilled' ? r.value : null))).toEqual([10, 20, 30, 40]);
  });

  it('never exceeds the concurrency cap of in-flight workers', async () => {
    let inFlight = 0;
    let peak = 0;
    const release: Array<() => void> = [];
    const gate = () => new Promise<void>((r) => release.push(r));

    const items = [0, 1, 2, 3, 4, 5];
    const done = mapWithConcurrency(items, 2, async () => {
      inFlight++;
      peak = Math.max(peak, inFlight);
      await gate();
      inFlight--;
      return true;
    });

    // Let the pool spin up, then drain the gates in waves.
    for (let i = 0; i < items.length; i++) {
      // Give microtasks a chance so the pool starts as many as allowed.
      await new Promise((r) => setTimeout(r, 5));
      release.shift()?.();
    }
    await done;
    expect(peak).toBe(2);
  });

  it('captures a thrown worker as a rejected result WITHOUT aborting the batch', async () => {
    const out = await mapWithConcurrency([1, 2, 3], 3, async (n) => {
      if (n === 2) throw new Error('boom-2');
      return n;
    });
    expect(out[0]).toMatchObject({ status: 'fulfilled', value: 1 });
    expect(out[1].status).toBe('rejected');
    expect(out[1].status === 'rejected' && String((out[1].reason as Error).message)).toMatch(/boom-2/);
    expect(out[2]).toMatchObject({ status: 'fulfilled', value: 3 });
  });

  it('clamps concurrency to [1, items.length] and handles an empty list', async () => {
    expect(await mapWithConcurrency([], 4, async () => 1)).toEqual([]);
    const out = await mapWithConcurrency([1, 2], 99, async (n) => n);
    expect(out.map((r) => (r.status === 'fulfilled' ? r.value : null))).toEqual([1, 2]);
  });
});
