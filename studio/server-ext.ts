// studio/server-ext.ts
//
// STUDIO TOOLING — the studio's server half, composed onto the FRAMEWORK hub via
// `hub.use(ext)` (CONTRACTS §1.1, C17). Everything here is developer-tooling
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

import { isAllowed, type Client } from '../server/session';
import type { HubExtension, JoinContext, SessionHub } from '../server/hub';

// ---- registry / checkpoint shapes (CONTRACTS §5 read-only queries) -----------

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

// ---- side-channel intents (CONTRACTS §5/§10, Phase 3) ------------------------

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
const GATED_CAPABILITIES = ['entity.save', 'studio.steer', 'studio.publish'];

// The capability each side-channel intent requires (the capability matrix, §5/§10).
// chat/annotate/steer all need `studio.steer` (direct the agent); commit needs
// `studio.publish` (operator-gated, C15). Checked against the session's frozen
// baseline authority — never the active spec (C6).
const INTENT_CAPABILITY: Record<StudioIntentType, string> = {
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
  vouchActor(sessionId: string, actor: string): void;
  isVouched(sessionId: string, actor: string | null): boolean;
  markAgent(sessionId: string, label?: string): void;
  broadcastFrame(sessionId: string, dataUrl: string): void;
  // Outbound agent telemetry (CONTRACTS §5/§8). agent-stream carries the agent's
  // chain-of-thought / tokens; it streams to EVERY client in the session — a
  // deliberately accepted exfiltration tradeoff for a local dev tool (§8/C18).
  broadcastAgentStream(sessionId: string, kind: 'cot' | 'token', text: string): void;
  // Structured agent/driver log line (generation lifecycle, errors), same fan-out.
  broadcastAgentLog(sessionId: string, level: string, text: string): void;
  listSessions(): SessionMeta[];
  listCheckpoints(): CheckpointMeta[];
  // Subscribe to side-channel intents as they arrive (the steer loop / publish-back
  // consume this). Returns an unsubscribe function.
  onIntent(cb: (intent: StudioIntent) => void): () => void;
  // The ordered intent log recorded for a session (read-only snapshot).
  intentsFor(sessionId: string): StudioIntent[];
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
  };

  /**
   * Handle one side-channel intent (chat/steer/annotate/commit, CONTRACTS §5/§10).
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

  const metaFor = (sessionId: string): StudioSessionState => {
    let m = meta.get(sessionId);
    if (!m) {
      m = { label: '', agentAttached: false, lastFrame: null };
      meta.set(sessionId, m);
    }
    return m;
  };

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
    // ---- hub hooks (CONTRACTS §1.1) --------------------------------------

    // Authentication boundary (§5/§10). On a TOKENED session a privileged-role claim
    // must present a valid token, or be a server-vouched actor (the studio's own
    // agent). Otherwise the role is DOWNGRADED to `watch` — never rejected. On an
    // un-tokened session this is inert (the default path is unchanged).
    beforeJoin(ctx: JoinContext): JoinContext {
      if (tokens.has(ctx.session) && roleIsPrivileged(ctx.sessionObj.authority, ctx.role)) {
        const presented = typeof ctx.token === 'string' ? ctx.token : '';
        const authed =
          presented === tokens.get(ctx.session) || isVouched(ctx.session, ctx.actor);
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

    // Studio frames (CONTRACTS §5): read-only registry/checkpoint queries. They are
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
      const frame = { t: 'frame', session: sessionId, data: dataUrl };
      for (const c of session.clients) {
        if (c.role !== 'watch') continue;
        try {
          c.send(frame);
        } catch {
          /* a dead connection is reaped on its own close event */
        }
      }
    },

    /**
     * Relay the agent's chain-of-thought / tokens to EVERY client in the session
     * (CONTRACTS §5 agent-stream). Unlike screencast frames (watch-only), CoT streams
     * to all roles — a deliberately accepted exfiltration tradeoff for a local dev
     * tool (§8/C18). Server-originated telemetry: never an op, never authoritative.
     */
    broadcastAgentStream(sessionId: string, kind: 'cot' | 'token', text: string): void {
      const session = hub.sessions.get(sessionId);
      if (!session) return;
      const msg = { t: 'agent-stream', session: sessionId, kind, text };
      for (const c of session.clients) {
        try {
          c.send(msg);
        } catch {
          /* a dead connection is reaped on its own close event */
        }
      }
    },

    /** Relay a structured agent/driver log line to every client in the session (§5). */
    broadcastAgentLog(sessionId: string, level: string, text: string): void {
      const session = hub.sessions.get(sessionId);
      if (!session) return;
      const msg = { t: 'agent-log', session: sessionId, level, text };
      for (const c of session.clients) {
        try {
          c.send(msg);
        } catch {
          /* a dead connection is reaped on its own close event */
        }
      }
    },

    /**
     * Read-only registry of live sessions (CONTRACTS §5), ordered by creation time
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
            presence: s.presence(),
            watchers: watcherCount(s.id),
            hasFrame: m.lastFrame != null,
            agent: m.agentAttached,
          };
        });
    },

    /**
     * Publishable checkpoints = the active project's fixtures MINUS the scaffolding
     * (seed data / canned nav surface). Read-only (CONTRACTS §5 checkpoint-list); the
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
