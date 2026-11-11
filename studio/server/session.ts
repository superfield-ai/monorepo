// server/session.ts
//
// FRAMEWORK CORE — the authoritative in-session shared-state service (protocol §8,
// C17). This file is PURE framework: it knows about sessions, specs, docs, nav,
// roles, authority (C6), broadcast, presence, and seeding a session from a version
// of record. It knows NOTHING about screencast, session registries, tokens, agents,
// or intents — those are studio TOOLING concerns and live in `studio/server-ext.ts`,
// composed onto the hub via `hub.use(ext)` (architecture §1.1). The studio uses the
// fabric; it is never conflated with it.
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
// in the session — this is what makes A's spec-op appear for B (protocol §8.1).
//
// The server is the SOLE authority boundary (C6): roles are enforced here, on the
// server, against the BASELINE authority policy pinned at session creation — never
// the mutable active spec. A spec/UI can never widen what an actor may do.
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
//       authority (mutating ops stay denied like any other unprivileged role). The
//       studio extension relays screencast frames to it; the framework core only
//       knows it is a no-authority, non-participant role.

import { readFileSync } from 'node:fs';
import { join } from 'node:path';

import { containedPath } from './path-contain';

// The domain spec is untrusted dynamic JSON — typed loosely on purpose (C5).
type Spec = Record<string, any>;

/**
 * Resolve and load a named seed fixture from `fixturesDir`, with the SHARED containment
 * guard (C5): only a bare fixture base name inside `fixturesDir` is reachable; a
 * `..`-escape, an absolute path, OR A SYMLINK that escapes the fixtures dir resolves to
 * null, and a missing/unreadable/non-JSON file resolves to null. The seed name is
 * client-supplied (the `join` frame's `seed`) and this turns it into the authoritative
 * active spec, so it routes through the same `containedPath` helper as the static
 * routes — the symlink defense the inline copy previously LACKED now covers it too. The
 * caller (getOrCreate) treats null as a LOUD fallback to the baseline — a hostile or bad
 * seed never silently wins.
 */
export function loadSeedFixture(fixturesDir: string, name: string): Spec | null {
  if (typeof fixturesDir !== 'string' || typeof name !== 'string' || !name) {
    return null;
  }
  const file = name.endsWith('.json') ? name : `${name}.json`;
  const abs = containedPath(fixturesDir, file);
  if (!abs) return null;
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
  // Injectable creation time for deterministic registry-ordering tests.
  createdAt?: number;
}

export class Session {
  id: string;
  spec: Spec;
  authority: { roles: Record<string, any>; actions: any[] };
  documents: any[];
  nav: { docId: string | null; headingId: string | null };
  // Additive session-scoped collections (Operator Console, issue #26). These are
  // shared session STATE — like `documents`/`nav` — bound BY PATH from a spec
  // (`session.variants`, `session.grades`, `session.summary`, `session.tasks`;
  // protocol §3.3 "into session state"). They are NOT vocabulary/schema (no new
  // component, capability, or spec key) and add no wire FRAME type: the client
  // store already consumes exactly these keys off a `state` frame (chord-runtime-js/store.js
  // `_mergeState`). Seeding + broadcasting them here simply completes that existing
  // session-state contract so an operator-console spec's `session.*` binds RESOLVE
  // online (else the C4 "0 unresolved bindings" gate fails). Deterministically
  // loaded from the active project's seed.json; empty for projects (e.g. the
  // markdown editor) whose surfaces never bind them, so their frames are unaffected
  // in behaviour. Authority is unchanged (C6): these are read/observe state.
  variants: any[];
  grades: any[];
  summary: any;
  tasks: any[];
  clients: Set<Client>;
  // When this session was created (ms epoch). A neutral creation fact the studio
  // registry orders rows by; the framework itself does not maintain a registry.
  createdAt: number;
  // The version-of-record fixture this session was seeded from ('baseline' when
  // unseeded). The authority floor is always the baseline; this is descriptive.
  seedName: string;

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
    // SCOUT(studio-token-gate-origin-and-baseline) EDIT: authority below is frozen from this on-disk baseline.json, which
    // agent/publish.ts can overwrite (SUITE-2); load `roles`/`actions` from a pinned source publish never writes (or
    // verify them against a pin) and keep only the active spec seeded from baseline.json.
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

    // Additive session collections (see field docs above). Seeded from seed.json;
    // default empty so a project that does not provide them (and never binds them)
    // broadcasts empty collections — no missing-binding, no behaviour change.
    this.variants = clone(seed.variants || []);
    this.grades = clone(seed.grades || []);
    this.summary = clone(seed.summary ?? null);
    this.tasks = clone(seed.tasks || []);

    this.clients = new Set();

    this.createdAt = typeof opts.createdAt === 'number' ? opts.createdAt : Date.now();
    this.seedName = opts.seedName || 'baseline';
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

  /**
   * The full authoritative state frame (protocol §8.1). Carries the session-scoped
   * collections a spec binds by path (`documents`/`nav` plus the additive
   * `variants`/`grades`/`summary`/`tasks` the Operator Console binds — protocol
   * §3.3 "into session state"). The client store reads exactly these keys
   * (chord-runtime-js/store.js `_mergeState`); projects that seed none broadcast empty ones,
   * so behaviour is unchanged where they are unused.
   */
  snapshot() {
    return {
      t: 'state',
      session: this.id,
      spec: this.spec,
      documents: this.documents,
      nav: this.nav,
      presence: this.presence(),
      variants: this.variants,
      grades: this.grades,
      summary: this.summary,
      tasks: this.tasks,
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

  // ---- lifecycle ----------------------------------------------------------

  /**
   * Attach a joined client; reply with full state to all (so presence updates).
   * Screencast frame replay for a late-joining watcher is a studio concern handled
   * by the studio extension's `onJoin` hook (architecture §1.1), not here.
   */
  join(client: Client): void {
    this.clients.add(client);
    this.broadcast();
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
    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: if the TypeScript server is kept, drop the `nav`
    // exemption to match the Rust server, so a `watch` client cannot move an editor's cursor (SUITE-6).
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
    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: decision pending: an array `patch` passes here but
    // gets `bad-patch` in chord-server-rs; align with the reference server or drop the byte-compatibility claim (SUITE-12).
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
  // runtime's job (C9, chord-runtime-js/validator.js) — doing it here would suppress the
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
