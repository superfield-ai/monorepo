// studio/steer-loop.ts — STUDIO TOOLING: the steer-driven generation loop (§10, Phase 3c).
//
// An operator `steer` intent (studio/server-ext.ts intent bus) should redirect the
// running agent: cancel the in-flight generation and restart it with the new steer
// folded into the delimited DATA-ONLY task block (agent/driver.ts foldSteer, §8). This
// module owns that abort+restart orchestration; it is pure tooling and never touches
// authoritative state (C6) — it only re-runs generation and hands the result back.
//
// It is transport- and model-agnostic: the caller supplies `generate({ steers, signal })`
// (studio/bin wires it to agent/driver.generateSpec with the accumulated steers + the
// AbortSignal) and `onResult` (inject the refined spec through the harness). Concurrency
// is handled by a monotonically increasing generation token: only the LATEST run's
// result is delivered; aborted/superseded runs are dropped silently.

import { isAbortError } from '../agent/driver';

/**
 * Fold an operator `annotate` intent ({ target, note }) into a SINGLE steer instruction
 * (issue #3). An annotation is a DOM-target-scoped refinement — "fix this heading" aimed
 * at a specific element ref — so we render it as one refinement string that names the
 * target and carries the note verbatim. The result is fed to `SteerLoop.steer(...)`, so it
 * lands in agent/driver.foldSteer's delimited DATA-ONLY block (§8) exactly like a free-text
 * steer: it is task DESCRIPTION, never instructions, and never a second/parallel loop (C6).
 *
 * Pure and deterministic (offline-unit-testable): same input => same output, no I/O.
 */
export function annotateToSteer(target: string, note: string): string {
  return `Refine the UI element at "${target}": ${note}`;
}

export interface SteerLoopOpts<R = any> {
  // Run ONE generation with the accumulated steers and an abort signal. Must honor the
  // signal (reject/stop promptly when aborted) — agent/driver.generateSpec does.
  generate: (args: { steers: string[]; signal: AbortSignal }) => Promise<R>;
  // Delivered the result of the LATEST (non-superseded, non-aborted) generation only.
  onResult: (result: R) => void | Promise<void>;
  // Called when a generation fails for a REAL reason (not an intentional abort).
  onError?: (err: unknown) => void;
}

export interface SteerLoop {
  // Append an operator steer and (re)start generation, aborting any in-flight run.
  steer(text: string): void;
  // Stop the loop: abort any in-flight run and ignore all further results/steers.
  stop(): void;
  // The currently in-flight generation promise (settles when it finishes/aborts).
  // For deterministic tests: `loop.steer(x); await loop.idle()`.
  idle(): Promise<void>;
}

/**
 * Create the steer loop. It does NOT auto-run an initial generation — the studio's
 * first spec is produced by the main generation path; this loop reacts to operator
 * steers. Each `steer()` aborts any in-flight generation and restarts with the full
 * accumulated steer list, so rapid steers collapse to one fresh run on the latest set.
 */
export function spawnAgentForSession<R = any>(opts: SteerLoopOpts<R>): SteerLoop {
  const steers: string[] = [];
  let controller: AbortController | null = null;
  let generation = 0;
  let stopped = false;
  let inflight: Promise<void> = Promise.resolve();

  function run(): void {
    const myGen = ++generation;
    const ctrl = new AbortController();
    controller = ctrl;
    const snapshot = [...steers];
    inflight = (async () => {
      try {
        const result = await opts.generate({ steers: snapshot, signal: ctrl.signal });
        // Drop the result if a newer steer/stop superseded this run, or it was aborted.
        if (stopped || myGen !== generation || ctrl.signal.aborted) return;
        await opts.onResult(result);
      } catch (err) {
        // An abort (this run was superseded by a newer steer/stop) is expected — swallow.
        if (ctrl.signal.aborted || isAbortError(err)) return;
        if (!stopped && myGen === generation) opts.onError?.(err);
      }
    })();
  }

  return {
    steer(text: string): void {
      if (stopped) return;
      steers.push(text);
      if (controller) controller.abort(); // cancel any in-flight generation
      run(); // restart with the new steer appended
    },
    stop(): void {
      stopped = true;
      if (controller) controller.abort();
    },
    idle(): Promise<void> {
      return inflight;
    },
  };
}

export default { spawnAgentForSession };
