// studio/publish-loop.ts — STUDIO TOOLING: the operator publish-back loop (§10, Phase 6).
//
// An operator `commit` intent (studio/server-ext.ts intent bus, gated on studio.publish)
// asks the studio to promote the session's CURRENT live spec to a git-tracked version of
// record. The server NEVER writes fixtures (C15): it only records the commit intent and
// hands it to a subscriber. This module owns the subscriber side — it serializes commits
// and drives a caller-supplied `publish` (studio/bin wires it to agent/publish.ts against
// the session's authoritative spec). Pure tooling: it never touches authoritative state
// (C6); publishing reads the already-authoritative spec and writes a file, nothing more.
//
// Commits are SERIALIZED on a promise chain so two rapid commits can never interleave
// their writes (a half-written fixture is never observable). Unlike the steer loop there
// is no abort/supersede: a publish is a short idempotent write, so every commit runs to
// completion in arrival order.

export interface PublishLoopOpts {
  // Publish ONE commit: resolve the spec to write and persist it, returning the path.
  // `name` is the operator-supplied version-of-record name (may be undefined => the
  // caller's default). Throwing routes to onError; it never breaks the chain.
  publish: (args: { name?: string }) => Promise<string>;
  // Called after a successful publish with the written path + the originating args.
  onPublished?: (path: string, args: { name?: string }) => void | Promise<void>;
  // Called when a publish throws (missing session, containment refusal, write error).
  onError?: (err: unknown, args: { name?: string }) => void;
}

export interface PublishLoop {
  // Enqueue a commit; publishes run in arrival order, one at a time.
  commit(args?: { name?: string }): void;
  // Stop the loop: ignore all further commits (in-flight ones still settle).
  stop(): void;
  // The tail of the serialized publish chain — `loop.commit(); await loop.idle()`.
  idle(): Promise<void>;
}

/**
 * Create the publish-back loop. It does not publish on its own — the studio subscribes
 * its {@link PublishLoop.commit} to the `commit` intent for a session. Each commit is
 * appended to a serialized chain so overlapping commits never interleave their writes.
 */
export function spawnPublishOnCommit(opts: PublishLoopOpts): PublishLoop {
  // The tail of the serialized chain. Each commit chains off it so writes are ordered
  // and non-overlapping. Errors are caught per-link so one bad commit never poisons the
  // chain (a later commit still runs).
  let chain: Promise<void> = Promise.resolve();
  let stopped = false;

  return {
    commit(args: { name?: string } = {}): void {
      if (stopped) return;
      chain = chain.then(async () => {
        if (stopped) return; // stopped between enqueue and execution — drop it
        try {
          const path = await opts.publish(args);
          if (!stopped) await opts.onPublished?.(path, args);
        } catch (err) {
          opts.onError?.(err, args);
        }
      });
    },
    stop(): void {
      stopped = true;
    },
    idle(): Promise<void> {
      return chain;
    },
  };
}

export default { spawnPublishOnCommit };
