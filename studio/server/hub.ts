// server/hub.ts
//
// FRAMEWORK CORE — the session hub (architecture §1.1, C17). It owns the live sessions,
// routes decoded /ws frames to the authoritative `Session`, seeds a new session from
// a named version of record, and exposes the SINGLE `hub.use(ext)` extension seam the
// studio tooling composes onto. It is PURE framework: it knows nothing about
// screencast, registries, tokens, or intents — those compose in through `ext`.
//
// Constraints self-verified here:
//   C5  frames are decoded as DATA only; a client's role claim is bound to the
//       connection at `join` and never re-read from later ops.
//   C6  authority lives in the Session, checked against the frozen baseline policy.
//       The extension seam MAY downgrade a requested role (token check) but can
//       NEVER widen it and NEVER applies a mutating op or broadcasts state.

import { Session, loadSeedFixture, type Client, type SessionOpts } from './session';

// The domain spec is untrusted dynamic JSON — typed loosely (C5).
type Spec = Record<string, any>;

/**
 * The context a `beforeJoin` hook inspects. The hook MAY return a context whose
 * `role` is a DOWNGRADE of the requested role (e.g. a tokenless privileged claim
 * downgraded to `watch`); it MUST NOT widen it, apply an op, or broadcast state.
 */
export interface JoinContext {
  session: string;
  actor: string | null;
  role: string;
  // SCOUT(studio-token-gate-origin-and-baseline) ADD: `vouch?: string;` on JoinContext, the one-time agent vouch
  // secret the join frame carries, checked by the studio extension's beforeJoin.
  token?: string;
  // The (already-created) authoritative session — read-only for the hook: an
  // extension reads `sessionObj.authority` to decide whether a role is gated.
  sessionObj: Session;
}

/**
 * The `hub.use(ext)` extension seam (architecture §1.1). An extension is a plain object
 * of optional hooks. Hooks may read state and write to their OWN side-channels, but
 * can NEVER apply a mutating op or broadcast authoritative `state` (only Session
 * does that, gated against the frozen baseline — C6).
 */
export interface HubExtension {
  // Inspect a join; MAY downgrade the requested role. MUST NOT widen. Returns the
  // (possibly role-downgraded) context, or void to leave it unchanged.
  beforeJoin?(ctx: JoinContext): JoinContext | void;
  // Presence/registry bookkeeping (the studio session registry, frame replay).
  onJoin?(client: Client): void;
  onLeave?(client: Client): void;
  // Claim an UNKNOWN (non-framework) /ws frame. Framework frames (join/doc-op/
  // spec-op/nav) are never routed here. Returns true if the extension handled it.
  handle?(client: Client, msg: any): boolean;
}

/**
 * Registry of live sessions keyed by session id. Transport-agnostic: it speaks to
 * `client` handles that expose `{ actor, role, send(obj) }`, so it can be driven by
 * real WebSockets (server/index.ts) or by in-memory fakes (tests).
 */
export class SessionHub {
  opts: SessionOpts;
  sessions: Map<string, Session>;
  // The single composed studio extension (architecture §1.1), or null for a bare
  // framework hub (the default the framework tests + flagship eval run against).
  ext: HubExtension | null;

  constructor(opts: SessionOpts = {}) {
    this.opts = opts; // { baseSpec?, seed?, fixturesDir? } forwarded to each Session
    this.sessions = new Map();
    this.ext = null;
  }

  /**
   * Compose a studio extension onto the hub (architecture §1.1). At most one extension
   * is registered (the studio's `studio/server-ext.ts`); a second call replaces it.
   */
  use(ext: HubExtension): this {
    this.ext = ext;
    return this;
  }

  /**
   * Get the session for `id`, creating it on first reference. The FIRST joiner pins
   * the seed: an optional `seedRef` (a fixture base name from the join frame) seeds
   * the new session's ACTIVE spec via loadSeedFixture — containment-guarded, with a
   * LOUD fallback to the baseline on miss/escape (a hostile seed never silently wins,
   * and the authority floor is the baseline regardless, C6). Subsequent references
   * reuse the existing session and ignore `seedRef`.
   */
  getOrCreate(id: string, seedRef?: string): Session {
    let s = this.sessions.get(id);
    if (!s) {
      let seedSpec: Spec | undefined;
      let seedName = 'baseline';
      if (seedRef && seedRef !== 'baseline') {
        const fixturesDir = this.opts.fixturesDir;
        const loaded = fixturesDir ? loadSeedFixture(fixturesDir, seedRef) : null;
        if (loaded) {
          seedSpec = loaded;
          seedName = seedRef;
        } else {
          // LOUD fallback (test-coverage policy): never silently honor a bad/escaping
          // seed — log it and fall through to the baseline spec.
          // eslint-disable-next-line no-console
          console.warn(
            `[session] seed '${seedRef}' not found or escaped containment for session ` +
              `'${id}'; falling back to baseline.`,
          );
        }
      }
      s = new Session(id, { ...this.opts, seedSpec, seedName });
      this.sessions.set(id, s);
    }
    return s;
  }

  /**
   * Route one decoded message from a client.
   * `client` is mutable: on `join` we bind { sessionId, actor, role } to it; later
   * ops use those bound values, NOT anything the op message claims (C5/C6).
   *
   * Framework frames (join/doc-op/spec-op/nav) are handled here against the
   * authoritative Session. Any OTHER frame is offered to the composed studio
   * extension's `handle` hook (studio frames: list-sessions, list-checkpoints,
   * chat/steer/annotate/commit, …); if no extension claims it, it is an error.
   */
  route(client: Client, msg: any): void {
    if (!msg || typeof msg !== 'object' || typeof msg.t !== 'string') {
      client.send({ t: 'error', reason: 'bad-message' });
      return;
    }

    if (msg.t === 'join') {
      if (typeof msg.session !== 'string' || typeof msg.actor !== 'string') {
        client.send({ t: 'error', reason: 'bad-join' });
        return;
      }
      // A connection holds ONE membership (PROD-04). Joining a different session
      // first detaches it from the old one, so it never keeps receiving that
      // session's state. Rejoining the same session keeps the single membership
      // (the client set is a Set, so no duplicate) and rebinds actor/role below.
      if (client.session && client.session.id !== msg.session) this.disconnect(client);
      // The ONLY place a role is asserted by the client (C5). It is bound to the
      // connection and never re-read from later op frames.
      client.sessionId = msg.session;
      client.actor = msg.actor;
      let role = typeof msg.role === 'string' ? msg.role : '';
      // An optional `seed` (fixture base name) rides the join frame. The first joiner
      // of a session pins it; it is containment-guarded with a LOUD baseline fallback
      // inside getOrCreate. Absent => 'baseline' (the default path, byte-identical).
      const seedRef = typeof msg.seed === 'string' ? msg.seed : undefined;
      const session = this.getOrCreate(msg.session, seedRef);

      // Extension seam (architecture §1.1): the studio's `beforeJoin` enforces the
      // per-session authentication boundary (protocol §8.3) — a tokenless privileged claim is
      // DOWNGRADED to `watch`, never rejected. It MAY only downgrade; identity stays
      // server-decided here (C5/C6). With no extension this block is inert, so the
      // bare-framework default path is unchanged.
      if (this.ext?.beforeJoin) {
        const next = this.ext.beforeJoin({
          session: msg.session,
          actor: client.actor,
          role,
          // SCOUT(studio-token-gate-origin-and-baseline) EDIT: also forward
          // `vouch: typeof msg.vouch === 'string' ? msg.vouch : undefined` into beforeJoin.
          token: typeof msg.token === 'string' ? msg.token : undefined,
          sessionObj: session,
        });
        if (next && typeof next.role === 'string') role = next.role;
      }
      client.role = role;

      client.session = session;
      session.join(client);
      this.ext?.onJoin?.(client);
      return;
    }

    // Framework ops (doc-op/spec-op/nav) require a prior join on this connection and
    // are applied to the authoritative Session.
    if (msg.t === 'doc-op' || msg.t === 'spec-op' || msg.t === 'nav') {
      const session = client.session;
      if (!session) {
        client.send({ t: 'error', reason: 'not-joined' });
        return;
      }
      session.handle(client, msg);
      return;
    }

    // Any other frame is a (potential) studio frame: offer it to the extension.
    if (this.ext?.handle && this.ext.handle(client, msg) === true) return;

    client.send({ t: 'error', reason: `unknown-op:${msg.t}` });
  }

  /** Remove a client from its session (on socket close). */
  disconnect(client: Client): void {
    const session = client.session;
    if (!session) return;
    session.leave(client);
    client.session = null;
    client.sessionId = null;
    this.ext?.onLeave?.(client);
    // Only drop the session if the registry still maps this id to THIS session.
    if (session.empty && this.sessions.get(session.id) === session) this.sessions.delete(session.id);
  }
}
