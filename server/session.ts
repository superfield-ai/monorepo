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

import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, normalize, relative, isAbsolute } from 'node:path';

// The domain spec is untrusted dynamic JSON — typed loosely on purpose (C5).
type Spec = Record<string, any>;

// ---- registry / checkpoint shapes (CONTRACTS §5 read-only queries) ----------

// One row of the hub-scoped session registry (server -> { t:'session-list' }).
// `seed` is the registry label of the fixture this session was seeded from
// (SINGLE field name `seedName` on Session; surfaced as `seed` on the wire).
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

/**
 * Resolve and load a named seed fixture from `fixturesDir`, with the SAME traversal
 * guard the static `/fixtures` route uses (C5): only a bare fixture base name inside
 * `fixturesDir` is reachable; a `..`-escape or absolute path resolves to null, and a
 * missing/unreadable/non-JSON file resolves to null. The caller (getOrCreate) treats
 * null as a LOUD fallback to the baseline — a hostile or bad seed never silently wins.
 */
export function loadSeedFixture(fixturesDir: string, name: string): Spec | null {
  if (typeof fixturesDir !== 'string' || typeof name !== 'string' || !name) {
    return null;
  }
  const file = name.endsWith('.json') ? name : `${name}.json`;
  // Strip leading `..` segments then re-check containment against fixturesDir.
  const rel = normalize(file)
    .replace(/^(\.\.([/\\]|$))+/, '')
    .replace(/^[/\\]+/, '');
  if (!rel) return null;
  const abs = join(fixturesDir, rel);
  const relCheck = relative(fixturesDir, abs);
  if (relCheck.startsWith('..') || isAbsolute(relCheck)) return null;
  try {
    const parsed = JSON.parse(readFileSync(abs, 'utf8'));
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
    return parsed;
  } catch {
    return null;
  }
}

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

// Capabilities that make a role "privileged" for the Phase-2 authentication gate:
// holding any of these means a role can WRITE/STEER/PUBLISH and therefore — on a
// session that has a registered token — must authenticate before it is honored. For
// the MVP the only such capability is `entity.save` (spec-op/doc-op); steer/publish
// capabilities arrive in later phases and are added here when they land.
const GATED_CAPABILITIES = ['entity.save'];

/**
 * Whether `role` holds a token-gated (write/steer/publish) capability under the
 * server's PINNED authority floor. `watch`/`viewer` hold none and so never need a
 * token; `editor` holds `entity.save` and so does. Checked against the SAME pinned
 * baseline policy `handle()` uses (never the mutable active spec), so a hostile seed
 * can no more change who is gated than it can change who may mutate (C6).
 */
export function roleIsPrivileged(
  authority: { roles?: Record<string, any>; actions?: any[] } | null | undefined,
  role: string,
): boolean {
  return GATED_CAPABILITIES.some((cap) => isAllowed(authority, role, cap));
}

export interface SessionOpts {
  baseSpec?: Spec;
  seed?: Spec;
  fixturesDir?: string;
  // The seeded ACTIVE spec (e.g. a published checkpoint a preview session opens on).
  // It seeds `this.spec` ONLY — `this.authority` is ALWAYS frozen from `baseSpec`, so a
  // hostile seedSpec can reshape surfaces but can NEVER widen authorization (C6).
  seedSpec?: Spec;
  // The registry label of the seed (the fixture name; 'baseline' when unseeded).
  seedName?: string;
  // Optional human label for the registry (e.g. set when the agent attaches).
  label?: string;
  // Injectable creation time for deterministic registry-ordering tests.
  createdAt?: number;
  // Back-reference to the owning hub (plumbed through getOrCreate). Later features
  // (intent fan-out, publish-back) reach the hub from a Session through this.
  hub?: SessionHub;
}

export class Session {
  id: string;
  spec: Spec;
  authority: { roles: Record<string, any>; actions: any[] };
  documents: any[];
  nav: { docId: string | null; headingId: string | null };
  clients: Set<Client>;
  // ---- registry metadata (CONTRACTS §5 read-only queries) -----------------
  // When this session was created (ms epoch); registry rows are ordered by it.
  createdAt: number;
  // The fixture label this session was seeded from ('baseline' when unseeded).
  // SINGLE canonical field name across the codebase: `seedName` (never `seedRef`).
  seedName: string;
  // Optional human label surfaced in the registry (set by markAgent()).
  label: string;
  // Whether the studio OWN agent actor is attached to this session.
  agentAttached: boolean;
  // Back-reference to the owning hub (set in getOrCreate); null for bare Sessions.
  hub: SessionHub | null;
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

    // The ACTIVE spec is seeded from `seedSpec` (a published checkpoint a preview
    // session opens on) when present, else from the baseline. With no seedSpec this
    // is byte-identical to clone(baseSpec) — the default ('baseline') path is unchanged.
    // CRUCIALLY this is the ONLY thing the seed influences: authority below is frozen
    // from baseSpec regardless, so "live" and "checkpoint/preview" differ ONLY in
    // which spec is active, never in who may mutate (C6).
    this.spec = clone(opts.seedSpec || baseSpec);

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

    // Registry metadata. `seedName` records WHICH fixture seeded the active spec
    // (the authority floor is always the baseline; this is purely descriptive).
    this.createdAt = typeof opts.createdAt === 'number' ? opts.createdAt : Date.now();
    this.seedName = opts.seedName || 'baseline';
    this.label = opts.label || '';
    this.agentAttached = false;
    this.hub = opts.hub || null;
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

  /**
   * Count of observe-only watch-role connections (C14). These are excluded from
   * `presence()` but surfaced separately so the registry can show viewer load.
   */
  watcherCount(): number {
    let n = 0;
    for (const c of this.clients) if (c.role === 'watch') n++;
    return n;
  }

  /** Whether a screencast frame has ever been relayed (registry display hint). */
  hasFrame(): boolean {
    return this.lastFrame != null;
  }

  /** One read-only registry row for this session (CONTRACTS §5 SessionMeta). */
  meta(): SessionMeta {
    return {
      id: this.id,
      seed: this.seedName,
      label: this.label,
      createdAt: this.createdAt,
      presence: this.presence(),
      watchers: this.watcherCount(),
      hasFrame: this.hasFrame(),
      agent: this.agentAttached,
    };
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
  // ---- Phase 2: per-session authentication boundary -----------------------
  // The per-session join secret. A session id present here is "tokened": a join
  // claiming a privileged (write/steer/publish) role must present a matching
  // `msg.token` (or be a vouched actor) or it is silently downgraded to `watch`.
  // A session id ABSENT here is un-tokened and accepts role claims exactly as
  // before (the non-breaking default path the existing tests/flagship rely on).
  tokens: Map<string, string>;
  // Server-vouched actor ids per session. The studio's OWN agent actor cannot
  // carry a token through the (frozen) browser runtime, so bin/studio vouches its
  // agent actor — a random nonce only the studio knows — server-side; a vouched
  // actor is authenticated WITHOUT a token. Identity stays server-decided: only
  // actor ids the studio explicitly vouched are trusted (C5).
  vouched: Map<string, Set<string>>;

  constructor(opts: SessionOpts = {}) {
    this.opts = opts; // { baseSpec?, seed?, fixturesDir? } forwarded to each Session
    this.sessions = new Map();
    this.tokens = new Map();
    this.vouched = new Map();
  }

  /**
   * Register the per-session join secret (Phase 2). Once set, a privileged-role join
   * for `sessionId` must present this exact token (or be a vouched actor) to keep its
   * role; otherwise it is downgraded to `watch`. Sessions with no registered token are
   * unaffected (default path unchanged). bin/studio mints + prints this secret.
   */
  registerToken(sessionId: string, token: string): void {
    if (typeof sessionId === 'string' && typeof token === 'string' && token) {
      this.tokens.set(sessionId, token);
    }
  }

  /** Whether `sessionId` has a registered token (i.e. its privileged joins are gated). */
  hasToken(sessionId: string): boolean {
    return this.tokens.has(sessionId);
  }

  /**
   * Vouch a specific actor id on a session: a join from this actor is authenticated
   * for a privileged role WITHOUT a token. Used by bin/studio so its OWN agent actor
   * (which joins through the token-less browser runtime) is privileged while every
   * other network client on a tokened session still needs the token.
   */
  vouchActor(sessionId: string, actor: string): void {
    if (typeof sessionId !== 'string' || typeof actor !== 'string' || !actor) return;
    let set = this.vouched.get(sessionId);
    if (!set) {
      set = new Set();
      this.vouched.set(sessionId, set);
    }
    set.add(actor);
  }

  /** Whether `actor` has been server-vouched on `sessionId`. */
  isVouched(sessionId: string, actor: string | null): boolean {
    if (actor == null) return false;
    const set = this.vouched.get(sessionId);
    return !!set && set.has(actor);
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
      s = new Session(id, { ...this.opts, seedSpec, seedName, hub: this });
      this.sessions.set(id, s);
    }
    return s;
  }

  /**
   * Read-only registry of live sessions (CONTRACTS §5), ordered by creation time
   * (then id) so the listing is stable across calls.
   */
  listSessions(): SessionMeta[] {
    return [...this.sessions.values()]
      .sort((a, b) => a.createdAt - b.createdAt || a.id.localeCompare(b.id))
      .map((s) => s.meta());
  }

  /**
   * Publishable checkpoints = the active project's fixtures MINUS the scaffolding
   * (seed data / canned nav surface). Read-only (CONTRACTS §5 checkpoint-list); the
   * server never writes fixtures (that is agent/publish.ts on explicit completion).
   */
  listCheckpoints(): CheckpointMeta[] {
    const fixturesDir = this.opts.fixturesDir;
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
  }

  /**
   * Mark a session as having the studio OWN agent actor attached, optionally setting
   * its registry label. No-op if the session does not exist.
   */
  markAgent(sessionId: string, label?: string): void {
    const s = this.sessions.get(sessionId);
    if (!s) return;
    s.agentAttached = true;
    if (typeof label === 'string' && label) s.label = label;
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

    // Read-only hub-scoped queries (CONTRACTS §5). Handled BEFORE join — they carry
    // no authority, mutate nothing, and never broadcast(). A connection may inspect
    // the registry / checkpoints without joining a session.
    if (msg.t === 'list-sessions') {
      client.send({ t: 'session-list', sessions: this.listSessions() });
      return;
    }
    if (msg.t === 'list-checkpoints') {
      client.send({ t: 'checkpoint-list', checkpoints: this.listCheckpoints() });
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
      // An optional `seed` (fixture base name) rides the join frame. The first joiner
      // of a session pins it; it is containment-guarded with a LOUD baseline fallback
      // inside getOrCreate. Absent => 'baseline' (the default path, byte-identical).
      const seedRef = typeof msg.seed === 'string' ? msg.seed : undefined;
      const session = this.getOrCreate(msg.session, seedRef);

      // Phase 2 authentication boundary. On a TOKENED session a privileged-role
      // claim (one that can write/steer/publish) must present a valid token, or be a
      // server-vouched actor (the studio's own agent). Otherwise the role is SILENTLY
      // downgraded to `watch` — no error spam, no authority spoofing: the connection
      // simply observes. Identity (role) stays server-decided here (C5/C6). On an
      // un-tokened session this whole block is inert, so the default path is unchanged.
      if (
        this.tokens.has(msg.session) &&
        roleIsPrivileged(session.authority, client.role)
      ) {
        const presented = typeof msg.token === 'string' ? msg.token : '';
        const authed =
          presented === this.tokens.get(msg.session) ||
          this.isVouched(msg.session, client.actor);
        if (!authed) client.role = 'watch';
      }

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
