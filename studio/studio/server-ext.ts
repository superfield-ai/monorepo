// studio/server-ext.ts
//
// STUDIO TOOLING — the studio's server half, composed onto the FRAMEWORK hub via
// `hub.use(ext)` (architecture §1.1, C17). Everything here is developer-tooling
// concern that must NEVER live in `server/` (the pure framework core): the
// screencast relay, the session registry, the per-session token-authentication
// boundary, and (later phases) the chat/steer/annotate/commit intent bus.
//
// The extension obeys the seam's hard rule: it reads framework state and writes to
// its OWN side-channels, but it NEVER applies a mutating op and NEVER broadcasts the
// authoritative `state` frame — only `server/session.ts` does that, gated against
// the frozen baseline (C6). Its `beforeJoin` may only DOWNGRADE a role, never widen.
//
// Constraints self-verified here:
//   C6/C14 a tokenless privileged claim is downgraded to `watch` (observe-only, no
//          authority); the studio's own agent authenticates via a server-side vouch
//          of a random actor nonce, never by carrying the human token.
//   C5     studio frames (list-sessions/list-checkpoints) are read-only queries
//          decoded as data; they never mutate or broadcast authoritative state.

import { readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { randomBytes, timingSafeEqual } from 'node:crypto';

import { isAllowed, type Client } from '../server/session';
import type { HubExtension, JoinContext, SessionHub } from '../server/hub';

// Compare a presented session token with the issued one in constant time. A
// different length is refused before the compare: the length is not a secret, and
// timingSafeEqual needs equal-length buffers. An empty issued token never matches.
export function tokenMatches(presented: string, expected: string): boolean {
  const a = Buffer.from(presented, 'utf8');
  const b = Buffer.from(expected, 'utf8');
  if (b.length === 0 || a.length !== b.length) return false;
  return timingSafeEqual(a, b);
}

// ---- registry / checkpoint shapes (protocol §8.2 read-only queries) -----------

// One row of the hub-scoped session registry (server -> { t:'session-list' }).
// `seed` is the version-of-record label the session was seeded from.
export interface SessionMeta {
  id: string;
  seed: string;
  label: string;
  createdAt: number;
  presence: string[];
  watchers: number;
  hasFrame: boolean;
  agent: boolean;
}

// One publishable checkpoint = a project fixture MINUS the scaffolding fixtures
// (seed data / the Agent-A nav surface), surfaced by { t:'checkpoint-list' }.
export interface CheckpointMeta {
  name: string;
  mtime: number;
  bytes: number;
}

// Fixtures that are scaffolding, NOT publishable checkpoints: the deterministic
// seed data and the canned Agent-A nav surface. Everything else under a project's
// fixtures dir is a version-of-record a fresh session can be seeded from.
const SCAFFOLDING = new Set(['seed.json', 'nav-surface.json']);

// ---- runtime session-fork seam (issue #8 scout — resolves #6's open_questions) ----
//
// What #6 (new-session-from-checkpoint) needs: the scout DEFINED + armed the `forkSession`
// primitive; issue #6 WIRED it to the operator-gated `{ t:"fork", session, from }` /ws frame
// (see `handle`/`handleFork`) and the `onFork` subscription studio/bin uses to attach the
// fork's own generation loop. See protocol §8.2.

/** Options for {@link StudioExt.forkSession}. */
export interface ForkSessionOptions {
  // The version-of-record (checkpoint) name to seed the new session's active spec from.
  // Flows through the SAME containment-guarded seed plumbing a join `seed` uses; a
  // miss/escape falls back LOUDLY to baseline (C6 — the authority floor stays baseline).
  from: string;
  // Optional explicit new session id; a unique one is derived from `from` if absent.
  sessionId?: string;
  // Optional agent actor to server-vouch on the new session (so the forked session's
  // OWN agent is privileged token-free, exactly like the up-front sessions in main()).
  // SCOUT(studio-token-gate-origin-and-baseline) EDIT: this name is no longer vouched; it only names the actor
  // that joins with the secret forkSession mints.
  agentActor?: string;
  // Whether the forked EDITABLE session should attach a generation loop (see the
  // decision recorded in architecture §5). This module only DECLARES the intent; spawning
  // the loop is studio/bin's job. Defaults to true (an editable fork is agent-driven).
  attachLoop?: boolean;
}

/** Result of a {@link StudioExt.forkSession} — the operator client receives this. */
export interface ForkResult {
  // The new (now-live) session id, registered in listSessions().
  sessionId: string;
  // The version-of-record the new session was actually seeded from (baseline on a
  // LOUD fallback), read back off the framework Session (never the requested string).
  seed: string;
  // The freshly minted per-session token gating its privileged roles (§10). Delivered
  // to the REQUESTING operator as a non-authoritative reply — never broadcast (secret).
  token: string;
  // The vouched agent actor id, or null if none was requested.
  // SCOUT(studio-token-gate-origin-and-baseline) ADD: a `vouch: string | null` field, the one-time secret the
  // fork's agent loop joins with; the agent actor name stops being a credential.
  agentActor: string | null;
  // Whether studio/bin should attach a generation loop to this fork (the §10 decision).
  attachLoop: boolean;
}

// ---- side-channel intents (protocol §8.2, Phase 3) ------------------------

// The token-gated, NON-authoritative operator/agent intents. None mutates or
// broadcasts authoritative state (only spec-op/doc-op do that, C6); they ride a
// side-channel the studio consumes (the steer loop, publish-back).
export type StudioIntentType = 'chat' | 'steer' | 'annotate' | 'commit';

export interface StudioIntent {
  t: StudioIntentType;
  session: string;
  actor: string | null;
  // chat/steer/annotate carry free text; annotate also carries a DOM target ref.
  text?: string;
  target?: string;
  // commit may carry an OPTIONAL version-of-record name the operator is publishing
  // under (the wrapper's checkpoint field). Absent => studio/bin uses the session's
  // configured publish name. The publish itself is bin's job, never the server (C15).
  name?: string;
  // Server receive time (ms epoch) — the bus is ordered by arrival.
  at: number;
}

const INTENT_TYPES = new Set<StudioIntentType>(['chat', 'steer', 'annotate', 'commit']);

// Capabilities that make a role "privileged" for the authentication gate: holding
// any of these means a role can WRITE/STEER/PUBLISH and therefore — on a session
// that has a registered token — must authenticate before it is honored.
//   entity.save    -> spec-op/doc-op (editor/operator write to authoritative state)
//   studio.steer   -> chat/annotate/steer the agent (reviewer/operator side-channel)
//   studio.publish -> commit a steered preview as the version of record (operator)
// Exported so the capability-registry sync test (test/capability-registry.test.ts)
// can assert these tokens are registered in chord-runtime-js/capabilities.json and that each
// registry entry's `privileged` flag agrees with GATED membership (the normative
// registry is the source of record; this list must stay consistent with it).
export const GATED_CAPABILITIES = ['entity.save', 'studio.steer', 'studio.publish'];

// The capability each side-channel intent requires (the capability matrix, §5/§10).
// chat/annotate/steer all need `studio.steer` (direct the agent); commit needs
// `studio.publish` (operator-gated, C15). Checked against the session's frozen
// baseline authority — never the active spec (C6). Exported for the registry-
// consistency assertion in test/capability-registry.test.ts.
export const INTENT_CAPABILITY: Record<StudioIntentType, string> = {
  chat: 'studio.steer',
  annotate: 'studio.steer',
  steer: 'studio.steer',
  commit: 'studio.publish',
};

/**
 * Whether `role` holds a token-gated (write/steer/publish) capability under the
 * server's PINNED authority floor. `watch`/`viewer` hold none and so never need a
 * token; `editor` holds `entity.save` and so does. Checked against the SAME pinned
 * baseline policy the Session uses (never the mutable active spec), so a hostile
 * seed can no more change who is gated than it can change who may mutate (C6).
 */
export function roleIsPrivileged(
  authority: { roles?: Record<string, any>; actions?: any[] } | null | undefined,
  role: string,
): boolean {
  return GATED_CAPABILITIES.some((cap) => isAllowed(authority, role, cap));
}

// Per-session studio-owned metadata (NOT framework state): the most recent
// screencast frame (cached so a late-joining watcher paints the current view), the
// human registry label, and whether the studio agent is attached.
interface StudioSessionState {
  label: string;
  agentAttached: boolean;
  // The most recent screencast frame (a data: URL). CDP only emits frames on
  // change, so a watcher that joins AFTER the last change gets this cached frame
  // immediately instead of a blank <img>. Null until the first frame is relayed.
  lastFrame: string | null;
}

/**
 * The studio extension handle. It is a {@link HubExtension} (the hub calls its
 * hooks) AND exposes the studio's server-side methods (`registerToken`,
 * `vouchActor`, `markAgent`, `broadcastFrame`, registry queries) that
 * `studio/bin/studio.ts` and tests drive directly.
 */
export interface StudioExt extends HubExtension {
  registerToken(sessionId: string, token: string): void;
  hasToken(sessionId: string): boolean;
  // SCOUT(studio-token-gate-origin-and-baseline) EDIT: replace both with `vouchConnection(sessionId: string): string`
  // and a secret-based check such as `consumeVouch(sessionId: string, secret: string): boolean`; drop the name-keyed
  // isVouched from the public surface.
  vouchActor(sessionId: string, actor: string): void;
  isVouched(sessionId: string, actor: string | null): boolean;
  markAgent(sessionId: string, label?: string): void;
  broadcastFrame(sessionId: string, dataUrl: string): void;
  // Outbound agent telemetry (protocol §8.2; architecture §5). agent-stream carries the agent's
  // chain-of-thought / tokens; it streams to EVERY client in the session — a
  // deliberately accepted exfiltration tradeoff for a local dev tool (architecture §5/C18).
  broadcastAgentStream(sessionId: string, kind: 'cot' | 'token', text: string): void;
  // Structured agent/driver log line (generation lifecycle, errors), same fan-out.
  broadcastAgentLog(sessionId: string, level: string, text: string): void;
  // Client-mirror seam (issue #8, for #4): relay a NON-authoritative frame to every
  // joined client of a session. HARD-refuses an authoritative `state` frame (C6). Used
  // to mirror recorded chat intents to clients without any authoritative mutation.
  broadcastToClients(sessionId: string, frame: Record<string, any>): void;
  // Runtime session-fork seam (issue #8, resolves #6): create a NEW seeded session
  // after boot + mint/register its token (+ optional agent vouch). Callable primitive,
  // now WIRED to the `fork` /ws frame (`handle`→`handleFork`), which mints + delivers the
  // token to the requesting operator via a `session-forked` reply. See protocol §8.2.
  forkSession(opts: ForkSessionOptions): ForkResult;
  // Fork subscription (issue #6): studio/bin subscribes so it can attach the forked
  // EDITABLE session's own generation/steer/commit loops when a `fork` /ws frame is
  // honored (`attachLoop`). The server extension NEVER runs the harness itself (§10);
  // it only hands the ForkResult to in-process subscribers. Returns an unsubscribe fn.
  onFork(cb: (result: ForkResult) => void): () => void;
  listSessions(): SessionMeta[];
  listCheckpoints(): CheckpointMeta[];
  // Subscribe to side-channel intents as they arrive (the steer loop / publish-back
  // consume this). Returns an unsubscribe function.
  onIntent(cb: (intent: StudioIntent) => void): () => void;
  // The ordered intent log recorded for a session (read-only snapshot).
  intentsFor(sessionId: string): StudioIntent[];
}

/**
 * The SINGLE guarded client fan-out (C6). Relays one server-originated,
 * NON-authoritative frame to a session's joined clients, optionally restricted by
 * `filter` (e.g. watch-only for screencast frames). Every studio relay
 * (`broadcastFrame`, `broadcastAgentStream`, `broadcastAgentLog`, and the
 * chat-mirror / `broadcastToClients` path) routes through here, so there is exactly
 * ONE `session.clients` loop — no per-relay copy can drift out of guard.
 *
 * C6 HARD GUARD: only server/session.ts may emit the authoritative `state` frame
 * (gated against the frozen baseline authority). A relay that mirrored `state` would
 * be a false authority, so this REFUSES it LOUDLY (throws) BEFORE touching any
 * client — never a partial leak — rather than silently letting it through. This is
 * why the guard lives in the shared helper: adding a new caller-supplied-frame relay,
 * or extending an existing relay to take a caller frame, cannot bypass it. No-op if
 * the session does not exist.
 */
export function fanOutToClients(
  session: { clients: Set<Client> } | undefined,
  frame: Record<string, any>,
  filter?: (c: Client) => boolean,
): void {
  if (frame && frame.t === 'state') {
    throw new Error(
      'client fan-out: refusing to broadcast an authoritative `state` frame (C6)',
    );
  }
  if (!session) return;
  for (const c of session.clients) {
    if (filter && !filter(c)) continue;
    try {
      c.send(frame);
    } catch {
      /* a dead connection is reaped on its own close event */
    }
  }
}

/**
 * Mint a session's authentication credentials from ONE place (protocol §8.3/§10).
 * Both the up-front path (`studio/bin/studio.ts` main()) and the runtime fork path
 * (`forkSession` + the operator `fork` frame) derive their secret from this single
 * source, so the security parameters (token entropy/length, agent-actor format) can
 * never drift between the two paths — a change here updates every mint site at once.
 *   - `token`: the per-session join secret gating privileged roles — 24 random bytes,
 *     hex-encoded (48 hex chars).
 *   - `agentActor`: the studio's OWN agent actor id, a non-guessable nonce that is
 *     server-vouched so the agent is privileged token-free — `agent-<6 random bytes
 *     hex>` (`agent-` + 12 hex chars).
 * Each call site consumes the field(s) its path needs (an up-front session mints both;
 * `forkSession` mints the token while its agent actor rides in from the fork frame).
 */
// SCOUT(studio-token-gate-origin-and-baseline) EDIT: `agentActor` stays a display name only; the credential is the
// per-connection vouch secret from `vouchConnection`; update the doc comment above to match.
export function mintSessionCredentials(): { token: string; agentActor: string } {
  return {
    token: randomBytes(24).toString('hex'),
    agentActor: `agent-${randomBytes(6).toString('hex')}`,
  };
}

/**
 * Create the studio server extension, closing over the framework `hub` it composes
 * onto. Compose it with `hub.use(createStudioExt(hub))`.
 */
export function createStudioExt(hub: SessionHub): StudioExt {
  // The per-session join secret. A session id present here is "tokened": a join
  // claiming a privileged (write/steer/publish) role must present a matching token
  // (or be a vouched actor) or it is silently downgraded to `watch`. A session id
  // ABSENT here is un-tokened and accepts role claims as-is (non-breaking default).
  const tokens = new Map<string, string>();
  // SCOUT(studio-token-gate-origin-and-baseline) EDIT: key vouching by a server-held per-connection secret, not by actor
  // name: store `Map<sessionId, Set<vouchSecretHash>>` and have the agent present the one-time secret on join (SUITE-1).
  // Server-vouched actor ids per session. The studio's OWN agent actor cannot carry
  // a token through the (frozen) browser runtime, so bin/studio vouches its agent
  // actor — a random nonce only the studio knows — server-side; a vouched actor is
  // authenticated WITHOUT a token. Identity stays server-decided (C5).
  const vouched = new Map<string, Set<string>>();
  // Studio-owned per-session metadata (label / agent / cached frame).
  const meta = new Map<string, StudioSessionState>();
  // The side-channel intent bus (Phase 3): an ordered per-session log + live
  // subscribers. Intents NEVER mutate or broadcast authoritative state (C6); they
  // reach the agent/operator side-channel only. The studio consumes them.
  const intentLog = new Map<string, StudioIntent[]>();
  const intentSubs = new Set<(intent: StudioIntent) => void>();
  // Fork subscribers (issue #6): notified in-process when a `fork` /ws frame mints a
  // new editable session. studio/bin consumes this to attach the fork's own loops. The
  // ForkResult (incl. the token) never leaves the process here — the token reaches the
  // requesting operator ONLY via the direct `session-forked` reply, never a broadcast.
  const forkSubs = new Set<(result: ForkResult) => void>();

  const notifyFork = (result: ForkResult): void => {
    for (const cb of [...forkSubs]) {
      try {
        cb(result);
      } catch {
        /* a faulty subscriber must never break the bus or other subscribers */
      }
    }
  };

  /**
   * Client-mirror fan-out (issue #8 seam, now WIRED for #4). Relays a
   * NON-authoritative frame to every joined client of a session. Shared by the
   * public `broadcastToClients` method AND by `recordIntent` (which mirrors chat
   * intents). HARD-refuses an authoritative `state` frame (C6): a mirror can never
   * become a state-mutation path. No-op if the session does not exist.
   */
  const clientMirror = (sessionId: string, frame: Record<string, any>): void => {
    fanOutToClients(hub.sessions.get(sessionId), frame);
  };

  const recordIntent = (intent: StudioIntent): void => {
    let log = intentLog.get(intent.session);
    if (!log) {
      log = [];
      intentLog.set(intent.session, log);
    }
    log.push(intent);
    for (const cb of [...intentSubs]) {
      try {
        cb(intent);
      } catch {
        /* a faulty subscriber must never break the bus or other subscribers */
      }
    }
    // CLIENT-MIRROR (issue #8 seam, WIRED for #4). Mirror a recorded `chat` intent
    // back to every joined client as a NON-authoritative `chat-mirror` frame carrying
    // ONLY {t, session, actor, text, at} — never authoritative docs/state (C6/§10). The
    // agent's chat replies ride the SAME primitive (any server-side code may call
    // `broadcastToClients` with a chat-mirror frame). `clientMirror` hard-refuses a
    // `state` frame, so this can never become a state-mutation path. Chat is already
    // public telemetry (§8), so it fans out to every role like agent-stream/agent-log.
    if (intent.t === 'chat') {
      clientMirror(intent.session, {
        t: 'chat-mirror',
        session: intent.session,
        actor: intent.actor,
        text: intent.text,
        at: intent.at,
      });
    }
  };

  /**
   * Handle one side-channel intent (chat/steer/annotate/commit, protocol §8.2).
   * Token-gated and C6-safe: it requires a joined connection whose bound role is
   * PRIVILEGED (a tokenless privileged claim was already downgraded to `watch` at
   * join, so a still-privileged role here is authenticated). It records the intent on
   * the bus and NEVER mutates or broadcasts authoritative state. Always returns true
   * (the frame was claimed — whether recorded, denied, or rejected as malformed).
   */
  function handleIntent(client: Client, msg: any): boolean {
    const session = client.session;
    if (!session) {
      client.send({ t: 'error', reason: 'not-joined' });
      return true;
    }
    // Capability-gate the intent against the session's FROZEN baseline authority
    // (C6) — chat/annotate/steer need studio.steer; commit needs studio.publish. A
    // tokenless privileged claim was already downgraded to `watch` at join, so an
    // authorized role here is also authenticated (the token-gate, §10).
    const cap = INTENT_CAPABILITY[msg.t as StudioIntentType];
    if (!isAllowed(session.authority, client.role, cap)) {
      client.send({
        t: 'denied',
        op: msg.t,
        reason: `role '${client.role}' lacks capability '${cap}'`,
      });
      return true;
    }
    const text = typeof msg.text === 'string' ? msg.text : '';
    if ((msg.t === 'chat' || msg.t === 'steer') && !text) {
      client.send({ t: 'error', reason: `bad-intent:${msg.t} requires text` });
      return true;
    }
    if (msg.t === 'annotate' && (!text || typeof msg.target !== 'string' || !msg.target)) {
      client.send({ t: 'error', reason: 'bad-intent:annotate requires target+text' });
      return true;
    }
    const intent: StudioIntent = {
      t: msg.t,
      session: session.id,
      actor: client.actor,
      at: Date.now(),
    };
    if (msg.t === 'chat' || msg.t === 'steer') intent.text = text;
    if (msg.t === 'annotate') {
      intent.text = text;
      intent.target = msg.target;
    }
    // commit optionally names the version of record to publish under; the server only
    // RECORDS the intent (studio/bin performs the actual publish, C15).
    if (msg.t === 'commit' && typeof msg.name === 'string' && msg.name.trim()) {
      intent.name = msg.name.trim();
    }
    recordIntent(intent);
    return true;
  }

  /**
   * Handle one `fork` /ws frame (issue #6 — start a NEW editable live session from a
   * checkpoint, protocol §8.2). SECURITY-CRITICAL (protocol §8.3):
   *   - Requires a joined connection whose bound role holds `studio.publish` under the
   *     session's FROZEN baseline authority (C6). A tokenless privileged claim was
   *     already downgraded to `watch` at join, so a still-privileged role here is
   *     authenticated — a watcher can never fork.
   *   - `forkSession` mints + registers the new session's token (and vouches its agent
   *     actor) SYNCHRONOUSLY, before any socket can join it: no unauthenticated
   *     privileged-join window.
   *   - The secret token is delivered to ONLY the requesting operator (`session-forked`
   *     reply) — NEVER broadcast. In-process subscribers (studio/bin) are notified so an
   *     editable fork gets its own generation loop; the server never runs the harness.
   * Always returns true (the frame was claimed — recorded, denied, or rejected).
   */
  function handleFork(ext: StudioExt, client: Client, msg: any): boolean {
    const session = client.session;
    if (!session) {
      client.send({ t: 'error', reason: 'not-joined' });
      return true;
    }
    // Forking = creating a new editable version-of-record session: an operator-gated
    // (publish-level) capability, checked against the FROZEN baseline authority (C6).
    if (!isAllowed(session.authority, client.role, 'studio.publish')) {
      client.send({
        t: 'denied',
        op: 'fork',
        reason: `role '${client.role}' lacks capability 'studio.publish'`,
      });
      return true;
    }
    if (typeof msg.from !== 'string' || !msg.from) {
      client.send({ t: 'error', reason: 'bad-fork:from (a checkpoint name) is required' });
      return true;
    }
    // Mint the fork's OWN agent actor (a random nonce) so its editable generation loop
    // is privileged token-free, exactly like an up-front session's agent. Single-sourced
    // through mintSessionCredentials so its format matches every other mint site. An
    // editable fork attaches a loop by default; a caller may request a read-only fork.
    // SCOUT(studio-token-gate-origin-and-baseline) EDIT: the fork mints the name-based agent actor here and
    // forkSession vouches it by name; have forkSession mint a vouch secret via the new `vouchConnection`, carry it in
    // the ForkResult to studio/bin's onFork, and never put it in the `session-forked` reply below.
    const agentActor = mintSessionCredentials().agentActor;
    const attachLoop = msg.attachLoop !== false;
    const result = ext.forkSession({ from: msg.from, agentActor, attachLoop });
    // Deliver the secret token to ONLY the requesting (already-authenticated) operator
    // as a non-authoritative reply — NEVER broadcast (§10).
    client.send({
      t: 'session-forked',
      session: result.sessionId,
      seed: result.seed,
      token: result.token,
    });
    // Notify studio/bin (in-process) so it can attach the fork's loops when attachLoop.
    notifyFork(result);
    return true;
  }

  const metaFor = (sessionId: string): StudioSessionState => {
    let m = meta.get(sessionId);
    if (!m) {
      m = { label: '', agentAttached: false, lastFrame: null };
      meta.set(sessionId, m);
    }
    return m;
  };

  // SCOUT(studio-token-gate-origin-and-baseline) EDIT: remove or replace with a hashed one-time-secret lookup,
  // constant-time compare, single use (e.g. `consumeVouch(sessionId, secret)`), instead of matching the actor name.
  function isVouched(sessionId: string, actor: string | null): boolean {
    if (actor == null) return false;
    const set = vouched.get(sessionId);
    return !!set && set.has(actor);
  }

  /** Count observe-only watch-role connections on a live session (C14). */
  function watcherCount(sessionId: string): number {
    const session = hub.sessions.get(sessionId);
    if (!session) return 0;
    let n = 0;
    for (const c of session.clients) if (c.role === 'watch') n++;
    return n;
  }

  return {
    // ---- hub hooks (architecture §1.1) --------------------------------------

    // Authentication boundary (§5/§10). On a TOKENED session a privileged-role claim
    // must present a valid token, or be a server-vouched actor (the studio's own
    // agent). Otherwise the role is DOWNGRADED to `watch` — never rejected. On an
    // un-tokened session this is inert (the default path is unchanged).
    beforeJoin(ctx: JoinContext): JoinContext {
      if (tokens.has(ctx.session) && roleIsPrivileged(ctx.sessionObj.authority, ctx.role)) {
        const presented = typeof ctx.token === 'string' ? ctx.token : '';
        // SCOUT(studio-token-gate-origin-and-baseline) EDIT: replace `isVouched(ctx.session, ctx.actor)` with a check of a
        // vouch secret carried by the join (constant-time, single use, bound to this connection); the actor name alone never
        // authenticates, and a second connection under a vouched actor is refused (SUITE-1).
        // SCOUT(studio-token-gate-origin-and-baseline) TEST: `a_tokenless_join_with_the_agent_actor_name_is_bound_to_watch`;
        // the defeat run restores name-based vouching and shows it gets operator rights.
        const authed =
          tokenMatches(presented, tokens.get(ctx.session) ?? '') ||
          isVouched(ctx.session, ctx.actor);
        if (!authed) return { ...ctx, role: 'watch' };
      }
      return ctx;
    },

    // A watch-role client that joins AFTER the agent's last visual change still sees
    // the current view immediately: replay the cached frame (frames are watch-only).
    onJoin(client: Client): void {
      const sessionId = client.session?.id;
      if (!sessionId) return;
      const m = metaFor(sessionId);
      if (client.role === 'watch' && m.lastFrame) {
        try {
          client.send({ t: 'frame', session: sessionId, data: m.lastFrame });
        } catch {
          /* reaped on its own close event */
        }
      }
    },

    onLeave(_client: Client): void {
      /* watcher count is derived from live clients; nothing to unwind here */
    },

    // Studio frames (protocol §8.2): read-only registry/checkpoint queries. They are
    // pre-join, carry no authority, mutate nothing, and never broadcast `state`.
    handle(client: Client, msg: any): boolean {
      if (msg.t === 'list-sessions') {
        client.send({ t: 'session-list', sessions: this.listSessions() });
        return true;
      }
      if (msg.t === 'list-checkpoints') {
        client.send({ t: 'checkpoint-list', checkpoints: this.listCheckpoints() });
        return true;
      }
      if (msg.t === 'fork') {
        return handleFork(this, client, msg);
      }
      if (INTENT_TYPES.has(msg.t)) {
        return handleIntent(client, msg);
      }
      return false;
    },

    // ---- studio server-side methods (driven by bin/studio + tests) -------

    /**
     * Register the per-session join secret (§10). Once set, a privileged-role join
     * for `sessionId` must present this exact token (or be a vouched actor) to keep
     * its role; otherwise `beforeJoin` downgrades it to `watch`.
     */
    registerToken(sessionId: string, token: string): void {
      if (typeof sessionId === 'string' && typeof token === 'string' && token) {
        tokens.set(sessionId, token);
      }
    },

    /** Whether `sessionId` has a registered token (its privileged joins are gated). */
    hasToken(sessionId: string): boolean {
      return tokens.has(sessionId);
    },

    // SCOUT(studio-token-gate-origin-and-baseline) EDIT: change to `vouchConnection(sessionId: string): string` that mints
    // and returns a one-time vouch secret for the agent, handed over out of band; update callers in handleFork and bin/studio.ts.
    /**
     * Vouch a specific actor id on a session: a join from this actor is authenticated
     * for a privileged role WITHOUT a token. Used by bin/studio so its OWN agent actor
     * (which joins through the token-less browser runtime) is privileged while every
     * other network client on a tokened session still needs the token.
     */
    vouchActor(sessionId: string, actor: string): void {
      if (typeof sessionId !== 'string' || typeof actor !== 'string' || !actor) return;
      let set = vouched.get(sessionId);
      if (!set) {
        set = new Set();
        vouched.set(sessionId, set);
      }
      set.add(actor);
    },

    /** Whether `actor` has been server-vouched on `sessionId`. */
    isVouched,

    /**
     * Subscribe to side-channel intents (chat/steer/annotate/commit) as they arrive.
     * The studio's steer loop and publish-back consume this. Returns an unsubscribe fn.
     */
    onIntent(cb: (intent: StudioIntent) => void): () => void {
      intentSubs.add(cb);
      return () => intentSubs.delete(cb);
    },

    /** Read-only snapshot of the ordered intent log recorded for a session. */
    intentsFor(sessionId: string): StudioIntent[] {
      return [...(intentLog.get(sessionId) || [])];
    },

    /**
     * Subscribe to session forks (issue #6). studio/bin attaches the forked editable
     * session's own generation/steer/commit loops here when `attachLoop` is set. The
     * server extension never runs the harness itself (§10). Returns an unsubscribe fn.
     */
    onFork(cb: (result: ForkResult) => void): () => void {
      forkSubs.add(cb);
      return () => forkSubs.delete(cb);
    },

    /**
     * Mark a session as having the studio OWN agent actor attached, optionally
     * setting its registry label. No-op if the session does not exist.
     */
    markAgent(sessionId: string, label?: string): void {
      if (!hub.sessions.has(sessionId)) return;
      const m = metaFor(sessionId);
      m.agentAttached = true;
      if (typeof label === 'string' && label) m.label = label;
    },

    /**
     * Relay one screencast frame to a session's watch-role clients ONLY (C14/§6/§10).
     * Editors/viewers never receive `frame` frames. Caches the frame so a later
     * watcher gets the current view on join (see `onJoin`). No-op if the session does
     * not exist.
     */
    broadcastFrame(sessionId: string, dataUrl: string): void {
      const session = hub.sessions.get(sessionId);
      if (!session) return;
      metaFor(sessionId).lastFrame = dataUrl;
      // Watch-only delivery (C14): editors/viewers never receive `frame` frames. Routed
      // through the single guarded fan-out with a role filter (C6 guard applies).
      fanOutToClients(
        session,
        { t: 'frame', session: sessionId, data: dataUrl },
        (c) => c.role === 'watch',
      );
    },

    /**
     * Relay the agent's chain-of-thought / tokens to EVERY client in the session
     * (protocol §8.2 agent-stream). Unlike screencast frames (watch-only), CoT streams
     * to all roles — a deliberately accepted exfiltration tradeoff for a local dev
     * tool (architecture §5/C18). Server-originated telemetry: never an op, never authoritative.
     */
    broadcastAgentStream(sessionId: string, kind: 'cot' | 'token', text: string): void {
      // Fans out to EVERY role (not watch-only) via the single guarded fan-out (§8).
      fanOutToClients(hub.sessions.get(sessionId), {
        t: 'agent-stream',
        session: sessionId,
        kind,
        text,
      });
    },

    /** Relay a structured agent/driver log line to every client in the session (§5). */
    broadcastAgentLog(sessionId: string, level: string, text: string): void {
      fanOutToClients(hub.sessions.get(sessionId), {
        t: 'agent-log',
        session: sessionId,
        level,
        text,
      });
    },

    /**
     * Client-mirror seam (issue #8, for #4): relay a NON-authoritative frame to EVERY
     * joined client of a session. This is the primitive #4 uses to mirror a recorded
     * chat intent back to clients (a `chat-mirror` frame) — deliberately fanning out to
     * all roles like agent telemetry, since chat is already public (§8).
     *
     * C6 HARD GUARD: only server/session.ts may broadcast the authoritative `state`
     * frame (gated against the frozen baseline). A mirror that carried `state` would be
     * a false authority, so this REFUSES it LOUDLY (throws) rather than silently letting
     * it through. Server-originated telemetry only; never an op, never authoritative.
     * No-op if the session does not exist.
     */
    broadcastToClients(sessionId: string, frame: Record<string, any>): void {
      clientMirror(sessionId, frame);
    },

    /**
     * Runtime session-fork seam (issue #8 — resolves #6's three open_questions). A
     * callable primitive that creates a NEW seeded session AFTER boot (today all
     * sessions are minted up-front in main()) and arms its authentication:
     *
     *   (a) SESSION CREATION — reuses the SAME seed plumbing a join uses
     *       (hub.getOrCreate(id, from)): the active spec is seeded from the named
     *       version-of-record, containment-guarded, with a LOUD baseline fallback and
     *       the baseline authority FLOOR regardless of the seed (C6). No new
     *       authoritative write path is added.
     *   (b) TOKEN MINTING/DELIVERY — mints the fork's token and registers it (+ vouches
     *       its agent actor) SYNCHRONOUSLY here, before any socket can join the new
     *       session, so the protocol §8.3 gate is armed with no unauthenticated privileged-join
     *       window. The token is RETURNED to the (already-authenticated) requesting
     *       operator as a non-authoritative reply — never broadcast (it is a secret).
     *   (c) GENERATION-LOOP DECISION — an editable fork attaches its own generation loop
     *       by default (`attachLoop`); studio/bin spawns it. This module never runs the
     *       harness. See architecture §5 (the forked-session generation-loop decision).
     *
     * Issue #6 WIRES this to the `{ t:"fork" }` /ws frame (operator-gated in `handle`) and
     * fans the ForkResult to `onFork` subscribers (studio/bin attaches the fork's loop).
     */
    forkSession(opts: ForkSessionOptions): ForkResult {
      if (!opts || typeof opts.from !== 'string' || !opts.from) {
        throw new Error('forkSession: `from` (a version-of-record / checkpoint name) is required');
      }
      const sessionId =
        typeof opts.sessionId === 'string' && opts.sessionId
          ? opts.sessionId
          : `${opts.from}-fork-${randomBytes(4).toString('hex')}`;
      // (a) create the seeded session via the framework's own seed path.
      const session = hub.getOrCreate(sessionId, opts.from);
      // (b) mint + register the token BEFORE any join can reach this session (§10).
      // Single-sourced through mintSessionCredentials so the fork path's token entropy/
      // format is identical to the up-front path's (studio/bin main()).
      const token = mintSessionCredentials().token;
      this.registerToken(sessionId, token);
      const agentActor =
        typeof opts.agentActor === 'string' && opts.agentActor ? opts.agentActor : null;
      // SCOUT(studio-token-gate-origin-and-baseline) EDIT: vouch with the new secret-based call and return the secret
      // in the fork result instead of relying on the agent actor name.
      if (agentActor) this.vouchActor(sessionId, agentActor);
      // (c) declare the generation-loop decision (studio/bin acts on it).
      const attachLoop = opts.attachLoop ?? true;
      return { sessionId, seed: session.seedName, token, agentActor, attachLoop };
    },

    /**
     * Read-only registry of live sessions (protocol §8.2), ordered by creation time
     * (then id) so the listing is stable across calls. Presence + seed come from the
     * framework Session; label/agent/frame are studio-owned. Prunes studio metadata
     * for sessions the hub no longer holds.
     */
    listSessions(): SessionMeta[] {
      for (const id of [...meta.keys()]) {
        if (!hub.sessions.has(id)) meta.delete(id);
      }
      for (const id of [...intentLog.keys()]) {
        if (!hub.sessions.has(id)) intentLog.delete(id);
      }
      return [...hub.sessions.values()]
        .sort((a, b) => a.createdAt - b.createdAt || a.id.localeCompare(b.id))
        .map((s) => {
          const m = metaFor(s.id);
          return {
            id: s.id,
            seed: s.seedName,
            label: m.label,
            createdAt: s.createdAt,
            // SCOUT(studio-token-gate-origin-and-baseline) EDIT: this pre-join `session-list` leaks the vouched agent
            // actor name to tokenless clients (SUITE-1); once vouching is secret-based the name is harmless, else filter
            // vouched actors out of this presence.
            presence: s.presence(),
            watchers: watcherCount(s.id),
            hasFrame: m.lastFrame != null,
            agent: m.agentAttached,
          };
        });
    },

    /**
     * Publishable checkpoints = the active project's fixtures MINUS the scaffolding
     * (seed data / canned nav surface). Read-only (protocol §8.2 checkpoint-list); the
     * server never writes fixtures (that is agent/publish.ts on explicit completion).
     */
    listCheckpoints(): CheckpointMeta[] {
      const fixturesDir = hub.opts.fixturesDir;
      if (!fixturesDir) return [];
      let entries: string[];
      try {
        entries = readdirSync(fixturesDir);
      } catch {
        return [];
      }
      const out: CheckpointMeta[] = [];
      for (const file of entries) {
        if (!file.endsWith('.json') || SCAFFOLDING.has(file)) continue;
        let info;
        try {
          info = statSync(join(fixturesDir, file));
        } catch {
          continue;
        }
        if (!info.isFile()) continue;
        out.push({
          name: file.replace(/\.json$/, ''),
          mtime: info.mtimeMs,
          bytes: info.size,
        });
      }
      out.sort((a, b) => a.name.localeCompare(b.name));
      return out;
    },
  };
}
