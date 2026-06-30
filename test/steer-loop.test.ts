// test/steer-loop.test.ts — the steer-driven generation loop (CONTRACTS §10, Phase 3c).
//
// Exercises studio/steer-loop.ts (spawnAgentForSession) with a fully controllable fake
// `generate` (no model, no browser): a new steer must ABORT the in-flight generation and
// restart with the accumulated steers, only the LATEST run's result is delivered, an
// intentional abort is swallowed (no onError), and stop() halts everything.
//
// Loud-skip: no skip branches; deterministic + offline.
import { describe, it, expect } from 'vitest';

import { spawnAgentForSession } from '../studio/steer-loop';

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: any) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** A controllable fake generate that records each call and honors the abort signal. */
function makeGen() {
  const calls: { steers: string[]; signal: AbortSignal; d: ReturnType<typeof deferred<any>> }[] = [];
  const generate = ({ steers, signal }: { steers: string[]; signal: AbortSignal }) => {
    const d = deferred<any>();
    calls.push({ steers: [...steers], signal, d });
    // Mirror agent/driver.generateSpec: reject promptly with an AbortError on abort.
    const abort = () => {
      const e = new Error('aborted');
      e.name = 'AbortError';
      d.reject(e);
    };
    if (signal.aborted) abort();
    else signal.addEventListener('abort', abort, { once: true });
    return d.promise;
  };
  return { generate, calls };
}

describe('spawnAgentForSession — steer loop', () => {
  it('a steer triggers a generation with that steer; the result is delivered', async () => {
    const { generate, calls } = makeGen();
    const results: any[] = [];
    const loop = spawnAgentForSession({ generate, onResult: (r) => { results.push(r); } });

    loop.steer('use a tree');
    expect(calls).toHaveLength(1);
    expect(calls[0].steers).toEqual(['use a tree']);

    calls[0].d.resolve({ valid: true, spec: { name: 'tree' } });
    await loop.idle();
    expect(results).toEqual([{ valid: true, spec: { name: 'tree' } }]);
  });

  it('a new steer ABORTS the in-flight run and restarts with the accumulated steers', async () => {
    const { generate, calls } = makeGen();
    const results: any[] = [];
    const errors: any[] = [];
    const loop = spawnAgentForSession({ generate, onResult: (r) => { results.push(r); }, onError: (e) => errors.push(e) });

    loop.steer('a'); // run 0
    loop.steer('b'); // aborts run 0, starts run 1 with [a, b]

    expect(calls).toHaveLength(2);
    expect(calls[0].signal.aborted).toBe(true); // first run cancelled
    expect(calls[1].signal.aborted).toBe(false);
    expect(calls[1].steers).toEqual(['a', 'b']); // accumulated, in order

    // Only the latest run's result is delivered; the aborted run never is.
    calls[1].d.resolve({ valid: true, spec: { fresh: true } });
    await loop.idle();
    expect(results).toEqual([{ valid: true, spec: { fresh: true } }]);
    // an intentional abort is NOT an error.
    expect(errors).toEqual([]);
  });

  it('a resolved-but-superseded run does not deliver its result', async () => {
    const { generate, calls } = makeGen();
    const results: any[] = [];
    const loop = spawnAgentForSession({ generate, onResult: (r) => { results.push(r); } });

    loop.steer('a'); // run 0
    loop.steer('b'); // run 1 supersedes run 0
    // Even if run 0 somehow resolves (it was aborted), its result must be dropped.
    calls[0].d.resolve({ valid: true, spec: { stale: true } });
    calls[1].d.resolve({ valid: true, spec: { fresh: true } });
    await loop.idle();
    expect(results).toEqual([{ valid: true, spec: { fresh: true } }]);
  });

  it('reports a REAL generation failure via onError (not an abort)', async () => {
    const { generate, calls } = makeGen();
    const results: any[] = [];
    const errors: any[] = [];
    const loop = spawnAgentForSession({ generate, onResult: (r) => { results.push(r); }, onError: (e) => errors.push(e) });

    loop.steer('a');
    calls[0].d.reject(new Error('model exploded'));
    await loop.idle();
    expect(results).toEqual([]);
    expect(errors).toHaveLength(1);
    expect(String((errors[0] as Error).message)).toMatch(/model exploded/);
  });

  it('stop() aborts the in-flight run, suppresses its result, and ignores later steers', async () => {
    const { generate, calls } = makeGen();
    const results: any[] = [];
    const loop = spawnAgentForSession({ generate, onResult: (r) => { results.push(r); } });

    loop.steer('a'); // run 0
    loop.stop(); // aborts run 0
    expect(calls[0].signal.aborted).toBe(true);
    await loop.idle();

    loop.steer('b'); // ignored after stop
    expect(calls).toHaveLength(1); // no new generation
    expect(results).toEqual([]);
  });
});
