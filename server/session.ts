// server/session.ts
//
// Authoritative in-session shared-state service (CONTRACTS §5).
//
// A `Session` holds the AUTHORITATIVE state for one session id:
//   - spec       : the active domain spec (starts as the baseline; replaced by spec-op)
//   - documents  : the editable documents (deterministically loaded from the active
//                  project's tests/fixtures/seed.json)
//   - nav        : shared nav/cursor state { docId, headingId }
//   - clients    : the connected actors (presence)
//
// Every mutating op (doc-op / spec-op / nav) is applied to this authoritative
// state and then a FRESH full {t:"state",...} frame is broadcast to EVERY actor
// in the session — this is what makes A's spec-op appear for B (CONTRACTS §5).
//
// The server is the SOLE authority boundary (C6): roles are enforced here, on the
// server, against the active spec. A spec/UI can never widen what an actor may do.
//
// Constraints self-verified in this file:
//   C5  incoming specs/messages are untrusted: parsed as DATA only, never eval'd,
//       never executed; client role claims are accepted only at `join` and never
//       re-trusted on later ops (the connection's bound role is authoritative).
//   C6  the server is the sole authority: every MUTATING op is capability-checked
//       against an authorization policy PINNED to the baseline at session creation
//       — never the mutable active spec — so a spec-op can reshape the app but can
//       NEVER widen authentication, authorization, or the permitted mutation set
//       (PRD §4; WP §3). `nav` is shared view/cursor state (it changes what is
//       *shown*, not what is *permitted*) and so is not authority-gated.
//   C11 offline read only: there is no write/merge queue; doc body is last-writer-
//       wins (LWW) for the MVP; the server never reconciles divergent histories.
//   C14 the `watch` role is observe-only: excluded from presence and carrying no
//       authority (mutating ops stay denied like any other unprivileged role). It
//       receives relayed screencast `frame` frames; editors/viewers never do.

import { readFileSync } from 'node:fs';
import { join } from 'node:path';

// The domain spec is untrusted dynamic JSON — typed loosely on purpose (C5).
type Spec = Record<string, any>;

// A transport-agnostic client handle. Mutable: `join` binds the actor/role/session
// to it; real WebSockets (server/index.ts) and in-memory fakes (tests) both satisfy it.
export interface Client {
  actor: string | null;
  role: string;
  sessionId: string | null;
  session: Session | null;
  send(obj: any): void;
}

// Deep clone so each session owns its own mutable copy of the deterministic seed.
const clone = <T>(v: T): T => structuredClone(v);

// Load one fixture JSON from the active project's fixtures dir (NOT ../spec/). The
// fixtures dir is supplied by the SessionHub (server points it at the active project).
function loadJSON(fixturesDir: string, name: string): any {
  return JSON.parse(readFileSync(join(fixturesDir, name), 'utf8'));
}

// Fields of a document a doc-op is permitted to mutate. `headings` is derived and
// `id` is identity — neither is writable from a patch (C4: never inject data values
// into structural/derived fields via the wire).
const EDITABLE_DOC_FIELDS = new Set(['title', 'body']);

// Wire op -> the capability it requires. The capability must be granted to the
// actor's role *by a declared action in the active spec* (see `isAllowed`).
//   doc-op  : edit a document body          -> entity.save
//   spec-op : reshape the application surface -> entity.save (a privileged write;
//             the MVP's `editor` role holds it, `viewer` does not)
//   nav     : move the shared cursor         -> view.navigate
export const OP_CAPABILITY = Object.freeze({
  'doc-op': 'entity.save',
  'spec-op': 'entity.save',
  nav: 'view.navigate',
}) as Record<string, string>;

/**
 * Pure, server-side authority check (C6).
 *
 * An actor's `role` is allowed a `requiredCapability` iff the POLICY declares an
 * action that (a) carries that capability AND (b) is granted to the role in
 * `policy.roles[role]`. The caller passes the server's PINNED authorization policy
 * (`session.authority`, snapshotted from the baseline at session creation) — NEVER
 * the mutable active spec — so authorization can never be widened by a spec-op.
 * Unknown role / no matching granted action => denied (safe default).
 */
export function isAllowed(
  policy: { roles?: Record<string, any>; actions?: any[] } | null | undefined,
  role: string,
  requiredCapability: string,
): boolean {
  if (!policy || typeof role !== 'string') return false;
  const granted = policy.roles && policy.roles[role];
  if (!Array.isArray(granted)) return false;
  const actions = Array.isArray(policy.actions) ? policy.actions : [];
  for (const action of actions) {
    if (
      action &&
      action.capability === requiredCapability &&
      granted.includes(action.name)
    ) {
      return true;
    }
  }
  return false;
}

export interface SessionOpts {
  baseSpec?: Spec;
  seed?: Spec;
  fixturesDir?: string;
}

export class Session {
  id: string;
  spec: Spec;
  authority: { roles: Record<string, any>; actions: any[] };
  documents: any[];
  nav: { docId: string | null; headingId: string | null };
  clients: Set<Client>;
  // The most recent screencast frame (a data: URL), cached so a watcher that joins
  // AFTER the agent's last visual change still sees the current view immediately
  // (CDP only emits frames on change, so without this a late watcher gets a blank
  // <img> until the next change). Null until the first frame is relayed.
  lastFrame: string | null;

  /**
   * @param id
   * @param opts
   *   baseSpec/seed are injectable for tests; otherwise the deterministic
   *   baseline.json and seed.json are loaded from the active project's
   *   tests/fixtures dir (opts.fixturesDir).
   */
  constructor(id: string, opts: SessionOpts = {}) {
    this.id = id;
    const fixturesDir = opts.fixturesDir;
    const baseSpec: Spec =
      opts.baseSpec || loadJSON(fixturesDir!, 'baseline.json');
    const seed: Spec = opts.seed || loadJSON(fixturesDir!, 'seed.json');

    this.spec = clone(baseSpec);

    // C6 — the server is the SOLE authority boundary. The authorization policy
    // (which role holds which mutating capability) is PINNED to the baseline at
    // session creation and is NEVER re-derived from the active spec. A later
    // spec-op may reshape surfaces/views/actions for presentation, but `handle()`
    // always checks mutating ops against THIS frozen floor — not `this.spec` — so
    // no spec-op can grant a role (its own or another's) a capability the baseline
    // policy did not already confer (PRD §4; WP §3).
    this.authority = Object.freeze({
      roles: clone(baseSpec.roles || {}),
      actions: clone(baseSpec.actions || []),
    });

    this.documents = clone(seed.documents || []);
    this.nav = clone(seed.nav || { docId: null, headingId: null });

    this.clients = new Set();
    this.lastFrame = null;
  }

  // ---- presence -----------------------------------------------------------

  /**
   * Unique actor ids in first-seen order. Watch-role clients (C14) are observe-only
   * and excluded from presence — they are not participants in the session.
   */
  presence(): string[] {
    const seen: string[] = [];
    for (const c of this.clients) {
      if (c.role === 'watch') continue;
      if (c.actor != null && !seen.includes(c.actor)) seen.push(c.actor);
    }
    return seen;
  }

  // ---- state frame --------------------------------------------------------

  /** The full authoritative state frame (CONTRACTS §5 exact shape). */
  snapshot() {
    return {
      t: 'state',
      session: this.id,
      spec: this.spec,
      documents: this.documents,
      nav: this.nav,
      presence: this.presence(),
    };
  }

  /** Broadcast a fresh full state frame to EVERY actor in the session. */
  broadcast(): void {
    const frame = this.snapshot();
    for (const c of this.clients) {
      try {
        c.send(frame);
      } catch {
        /* a dead connection is reaped on its own close event */
      }
    }
  }

  /**
   * Relay one screencast frame to this session's watch-role clients ONLY (C14/§5/§6).
   * Editors/viewers never receive `frame` frames; only observe-only watchers do.
   */
  frame(dataUrl: string): void {
    this.lastFrame = dataUrl; // cache so a later-joining watcher gets the current view
    const msg = { t: 'frame', session: this.id, data: dataUrl };
    for (const c of this.clients) {
      if (c.role !== 'watch') continue;
      try {
        c.send(msg);
      } catch {
        /* a dead connection is reaped on its own close event */
      }
    }
  }

  // ---- lifecycle ----------------------------------------------------------

  /**
   * Attach a joined client; reply with full state to all (so presence updates). A
   * watch-role client (C14) ALSO immediately gets the most recent cached screencast
   * frame, if any, so the watch view paints the current view on connect instead of a
   * blank/broken <img> while waiting for the next visual change.
   */
  join(client: Client): void {
    this.clients.add(client);
    this.broadcast();
    if (client.role === 'watch' && this.lastFrame) {
      try {
        client.send({ t: 'frame', session: this.id, data: this.lastFrame });
      } catch {
        /* reaped on its own close event */
      }
    }
  }

  /** Detach a client; broadcast updated presence to the rest. */
  leave(client: Client): void {
    if (this.clients.delete(client)) {
      this.broadcast();
    }
  }

  get empty(): boolean {
    return this.clients.size === 0;
  }

  // ---- op handling --------------------------------------------------------

  /**
   * Handle one mutating op from a joined client. Returns true if state changed
   * (and was broadcast), false if the op was denied / invalid (a {t:"denied"} or
   * {t:"error"} frame is sent to the originating client only).
   */
  handle(client: Client, msg: any): boolean {
    const op = msg && msg.t;
    const cap = OP_CAPABILITY[op];
    if (!cap) {
      client.send({ t: 'error', reason: `unknown-op:${op}` });
      return false;
    }
    // C6: authority is checked against the server's PINNED baseline policy and the
    // connection's bound role — NEVER the mutable active spec. This is the invariant
    // that stops a spec-op from widening authorization: an editor can reshape the
    // app, but it can never grant itself or anyone else a mutating capability the
    // baseline policy did not already confer (PRD §4; WP §3). A `watch` client (C14)
    // holds no role capability, so this same check denies any mutating op it sends.
    //
    // `nav` is shared view/cursor state: it changes what is *shown*, not what is
    // *permitted* ("change what is shown or attempted, never what is permitted",
    // PRD §4; it is even allowed offline, C11). It is therefore not gated by the
    // authorization floor — any joined actor may move the shared cursor.
    if (op !== 'nav' && !isAllowed(this.authority, client.role, cap)) {
      client.send({
        t: 'denied',
        op,
        reason: `role '${client.role}' lacks capability '${cap}'`,
      });
      return false;
    }

    switch (msg.t) {
      case 'doc-op':
        if (!this.#applyDocOp(client, msg)) return false;
        break;
      case 'spec-op':
        if (!this.#applySpecOp(client, msg)) return false;
        break;
      case 'nav':
        this.#applyNav(msg);
        break;
    }
    this.broadcast();
    return true;
  }

  // Last-writer-wins on the document body/title (C11: no merge, no conflict
  // resolution — the most recent write wins).
  #applyDocOp(client: Client, msg: any): boolean {
    const doc = this.documents.find((d) => d.id === msg.docId);
    if (!doc) {
      client.send({ t: 'error', reason: `unknown-doc:${msg && msg.docId}` });
      return false;
    }
    const patch = msg && msg.patch;
    if (!patch || typeof patch !== 'object') {
      client.send({ t: 'error', reason: 'bad-patch' });
      return false;
    }
    for (const [k, v] of Object.entries(patch)) {
      if (EDITABLE_DOC_FIELDS.has(k) && (typeof v === 'string' || v == null)) {
        doc[k] = v;
      }
    }
    return true;
  }

  // C5/C6: the incoming spec is UNTRUSTED. It is JSON (parsed upstream) so it can
  // only be data — never code. We store it as the new authoritative spec and
  // re-broadcast it; we never eval it, never execute it. Crucially, any `roles`/
  // `actions` it carries are PRESENTATION ONLY — the server's authorization policy
  // is pinned to `this.authority` (snapshotted from the baseline at construction)
  // and is never re-derived from this spec, so a spec-op cannot widen who may
  // mutate. The widened claims may change what a client *attempts*; the server
  // still denies it. Deep schema validation/repair/fallback is intentionally the
  // runtime's job (C9, fabric/validator.js) — doing it here would suppress the
  // forced-failure degradation path, which depends on the server accepting an
  // invalid spec so the runtime can degrade it to a polymorphic default.
  #applySpecOp(client: Client, msg: any): boolean {
    const spec = msg && msg.spec;
    if (!spec || typeof spec !== 'object' || Array.isArray(spec)) {
      client.send({ t: 'error', reason: 'bad-spec' });
      return false;
    }
    this.spec = clone(spec);
    return true;
  }

  // Shared nav/cursor state. docId defaults to the current doc if omitted.
  #applyNav(msg: any): void {
    const docId = typeof msg.docId === 'string' ? msg.docId : this.nav.docId;
    const headingId =
      typeof msg.headingId === 'string' ? msg.headingId : null;
    this.nav = { docId, headingId };
  }
}

/**
 * Registry of live sessions keyed by session id. Transport-agnostic: it speaks to
 * `client` handles that expose `{ actor, role, send(obj) }`, so it can be driven by
 * real WebSockets (server/index.ts) or by in-memory fakes (tests).
 */
export class SessionHub {
  opts: SessionOpts;
  sessions: Map<string, Session>;

  constructor(opts: SessionOpts = {}) {
    this.opts = opts; // { baseSpec?, seed?, fixturesDir? } forwarded to each Session
    this.sessions = new Map();
  }

  getOrCreate(id: string): Session {
    let s = this.sessions.get(id);
    if (!s) {
      s = new Session(id, this.opts);
      this.sessions.set(id, s);
    }
    return s;
  }

  /**
   * Route one decoded message from a client.
   * `client` is mutable: on `join` we bind { sessionId, actor, role } to it; later
   * ops use those bound values, NOT anything the op message claims (C5/C6).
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
      // The ONLY place a role is asserted by the client (C5). It is bound to the
      // connection and never re-read from later op frames.
      client.sessionId = msg.session;
      client.actor = msg.actor;
      client.role = typeof msg.role === 'string' ? msg.role : '';
      const session = this.getOrCreate(msg.session);
      client.session = session;
      session.join(client);
      return;
    }

    // All other ops require a prior join on this connection.
    const session = client.session;
    if (!session) {
      client.send({ t: 'error', reason: 'not-joined' });
      return;
    }
    session.handle(client, msg);
  }

  /**
   * Relay one screencast frame to a session's watch-role clients (C14/§6/§10).
   * No-op if the session does not exist.
   */
  broadcastFrame(sessionId: string, dataUrl: string): void {
    const session = this.sessions.get(sessionId);
    if (!session) return;
    session.frame(dataUrl);
  }

  /** Remove a client from its session (on socket close). */
  disconnect(client: Client): void {
    const session = client.session;
    if (!session) return;
    session.leave(client);
    if (session.empty) this.sessions.delete(session.id);
  }
}
