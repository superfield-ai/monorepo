// studio/intent-dispatch.ts — STUDIO TOOLING: the operator-intent dispatch seam (§5/§10).
//
// A SINGLE documented dispatch over `StudioIntent.t`, extracted from studio/bin/studio.ts
// (the former inline `onIntent` closure, ~studio.ts:291) so that:
//   1. parallel operator-interaction features extend DISJOINT branches without editing
//      each other's routing (issue #8 seam), and
//   2. the routing is unit-testable OFFLINE with fake steer/publish loops (no server,
//      no browser, no model).
//
// It is strictly BEHAVIOUR-PRESERVING vs. the old inline closure: a `steer` intent with
// text calls `steerLoop.steer` exactly once; a `commit` intent calls `publishLoop.commit`
// exactly once with the optional name; anything for another session is ignored. It NEVER
// touches authoritative state (C6) — it only drives the studio's own tooling loops.
//
// Canonical docs: protocol §8.2 (side-channel intents), §13 (studio harness).

import type { StudioIntent } from './server-ext';
import type { SteerLoop } from './steer-loop';
import { annotateToSteer } from './steer-loop';
import type { PublishLoop } from './publish-loop';

export interface IntentDispatchDeps {
  // Only intents for THIS session are acted on (studio/bin subscribes per session).
  session: string;
  steerLoop: SteerLoop;
  publishLoop: PublishLoop;
  // Optional studio log relay (bin passes its `slog`); absent in unit tests.
  log?: (level: 'info' | 'warn' | 'error', text: string) => void;
}

/**
 * Route one recorded side-channel intent to the studio's tooling loops. This is the
 * documented extension point for the operator-interaction phase: each feature owns ONE
 * `case` and never edits the `steer`/`commit` cases.
 *
 *   steer    -> steerLoop.steer(text)            (Phase 3c; unchanged)
 *   commit   -> publishLoop.commit({ name })     (Phase 6/C15; unchanged)
 *   annotate -> #3 SLOT (behaviour-preserving no-op today)
 *   chat     -> mirrored to clients server-side (#4, server-ext client-mirror), not here
 */
export function dispatchStudioIntent(intent: StudioIntent, deps: IntentDispatchDeps): void {
  if (intent.session !== deps.session) return;
  const { steerLoop, publishLoop, log } = deps;
  switch (intent.t) {
    case 'steer':
      // Only a steer carrying text redirects the agent (matches the old closure guard).
      if (intent.text) {
        log?.('info', `steer received: ${JSON.stringify(intent.text.slice(0, 120))}`);
        steerLoop.steer(intent.text);
      }
      break;

    case 'commit':
      log?.('info', `commit received${intent.name ? ` (name=${intent.name})` : ''} — publishing the current spec…`);
      publishLoop.commit({ name: intent.name });
      break;

    // ANNOTATE (#3): fold the DOM target + note into ONE steer string and re-run
    // generation through the EXISTING steerLoop.steer path — the same accumulated steer
    // list + monotonic generation token, so the folded text lands in foldSteer's §8
    // DATA-ONLY block (never as instructions, never a second/parallel loop; C6). The
    // server already guarantees a valid annotate carries both target and text, but we
    // re-guard so a malformed intent is a no-op rather than a bad steer.
    case 'annotate':
      if (intent.target && intent.text) {
        const folded = annotateToSteer(intent.target, intent.text);
        log?.('info', `annotate received for ${JSON.stringify(intent.target)} — folding into a steer`);
        steerLoop.steer(folded);
      }
      break;

    // chat is a NON-authoritative frame mirrored to joined clients on the SERVER side
    // (#4, server-ext broadcastToClients client-mirror seam), so it needs no loop here.
    case 'chat':
    default:
      break;
  }
}

export default { dispatchStudioIntent };
