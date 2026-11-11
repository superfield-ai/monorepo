// agent/consumer.ts — the headless agent-consumer client (issue #24).
//
// A conformant docs/protocol.md §13 consumer that binds the spec DIRECTLY over
// /ws — entities, actions, roles, state — WITHOUT rendering. Pixels are for
// humans; the spec is the interface (whitepaper §4.8). This module lets an agent
// operate a generated application end to end (join → observe state → resolve spec
// bind paths → enumerate the role-scoped surface → invoke capability intents)
// with no browser and no DOM, and emit the protocol §6.1 ABSTRACT observation.
//
// The canonical `HeadlessConsumer` surface (types + method signatures) was cut by
// the phase scout (issue #30). Two issues bind it:
//
//   - #24 (this file) IMPLEMENTS the bodies against the real server core over /ws,
//     REUSING chord-runtime-js/store.js (transport, join frame, authoritative `state`
//     merge, `resolve(path)`, and the additive `result` event/`results` buffer seam)
//     and chord-runtime-js/validator.js (isomorphic diagnostics) UNCHANGED in semantics.
//   - #25 (MCP profile server) ADAPTS this surface: its `observe` tool returns the
//     same §6.1 `AbstractObservation` shape, and its `apply-action`/`emit-spec`
//     tools route through the same capability-intent path. #25 must NOT re-define a
//     second observation/invoke shape — it consumes this one. The exported contract
//     below (types + method signatures) is therefore FROZEN: do not fork it.
//
// Authority is entirely server-side (C6). This client sends the SAME §5 wire
// intents the browser store sends; the server applies or DENIES them against the
// baseline authorization policy PINNED at session creation — identically to the
// browser client. The effect of an invoked action is proven ONLY by the
// subsequent authoritative `state` broadcast (§6.3), never by a call returning.
//
// Canonical docs:
//   - docs/protocol.md §6.1  — the abstract (non-pixel) observation format.
//   - docs/protocol.md §6.2  — the WEB surface-class profile (dom/axTree/
//                              screenshot/console). A headless consumer MUST NOT
//                              emit these members — that is a different profile.
//   - docs/protocol.md §6.3  — determinism + state-transition effect evidence.
//   - docs/protocol.md §9    — the context ladder; a headless consumer verifies
//                              UP the ladder via state-transition evidence, not
//                              rungs 5–6 (DOM/screenshot).
//   - docs/protocol.md §13   — the headless / agent-consumer profile row.
//   - docs/protocol.md §8/§7, C6 — the /ws frame protocol and the authority boundary.

import { readFileSync } from 'node:fs';
import { WebSocket as NodeWebSocket } from 'ws';

// dev-scout (#70) seam, completed by #74: imported from chord-runtime-js/, the
// framework-neutral shared home decided in chord/REFACTOR-PLAN.md ("shared-module
// home") — the Lit client's directory (which held these modules pre-#74) is retired.
import { Store } from '../chord-runtime-js/store.js';
import { validateSpec } from '../chord-runtime-js/validator.js';
import * as registry from '../chord-runtime-js/registry.js';

// The domain spec is untrusted dynamic JSON — typed loosely (protocol §3, as in
// server/session.ts and agent/driver.ts).
type Spec = Record<string, any>;

/**
 * A shared-validator diagnostic (docs/protocol.md §5 / §6.1). The exact
 * `{ kind, message, path }` triple chord-runtime-js/validator.js emits, plus any captured
 * runtime errors. `path` is optional (some diagnostics are document-scoped).
 */
export interface Diagnostic {
  kind: string;
  message: string;
  path?: string;
}

/**
 * An observed capability / action RESULT (docs/protocol.md §6.1, §6.3). This is
 * the non-console surfacing of what the browser store today only `console.warn`s
 * — see the additive `result` event seam in chord-runtime-js/store.js. A result is evidence
 * of the server's authoritative verdict on an invoked action (C6): the effect is
 * proven by the subsequent authoritative `state` broadcast, never by this record
 * alone.
 *
 *   - `applied` — the op was accepted; the mutation appears in the next `state`.
 *   - `denied`  — the server refused the op against the pinned baseline policy
 *                 (§10 downgrade-never-widen); local state is unchanged.
 *   - `error`   — a malformed op (unknown-op / bad-spec / bad-patch, §5).
 */
export interface CapabilityResult {
  t: 'applied' | 'denied' | 'error';
  op?: string;
  capability?: string;
  reason?: string;
}

/**
 * The client's view of authoritative session/entity state (docs/protocol.md
 * §6.1 "state snapshot"). Mirrors the framework `state` frame (server/session.ts
 * `snapshot()`) minus the wire envelope — spec + documents + nav + presence.
 */
export interface StateSnapshot {
  spec: Spec | null;
  documents: any[];
  nav: { docId: string | null; headingId: string | null };
  presence: string[];
}

/**
 * The protocol §6.1 ABSTRACT observation — the non-pixel evidence a headless /
 * agent consumer reports on request. It carries EXACTLY three member families:
 * a state snapshot, capability/action results, and validator diagnostics. It
 * MUST NOT carry any §6.2 web surface-class member (dom / axTree / screenshot /
 * console): a headless consumer has no rendering surface, so those are a
 * different profile (§13). #25's MCP `observe` tool returns this same shape.
 */
export interface AbstractObservation {
  state: StateSnapshot;
  results: CapabilityResult[];
  diagnostics: Diagnostic[];
}

/**
 * An enumerated action available to the bound role (docs/protocol.md §3.2, §7).
 * `listActionsForRole()` returns exactly the actions the joined role is granted
 * by the active spec's role table — the presentation surface the role is offered.
 * Authority is still enforced server-side against the pinned baseline (C6), so an
 * enumerated action can still be DENIED on invoke if a spec-op widened the table.
 */
export interface RoleAction {
  name: string;
  capability: string;
}

/** Options for constructing a headless consumer (mirrors the chord-runtime-js/store.js join fields). */
export interface HeadlessConsumerOpts {
  session?: string;
  actor?: string;
  role?: string;
  wsUrl?: string | null;
  /** Version-of-record fixture that seeds the session's active spec (join `seed`). */
  seedRef?: string | null;
  /** Per-session token gating a privileged role (§10); sent only when set. */
  token?: string | null;
}

/**
 * The loud sentinel a scout stub method threw instead of silently returning a
 * fabricated success. Retained (and still exercised by the seam-shape lock) as
 * the canonical "not implemented" error factory; #24's real bodies below no
 * longer throw it, but a caller that reaches an un-joined server-backed method
 * still fails visibly rather than trusting a no-op (C8, "exit 0 ≠ done").
 */
export function stubNotImplemented(method: string): Error {
  return new Error(
    `[agent/consumer] HeadlessConsumer.${method}() is a dev-scout stub (issue #30) — ` +
      `implemented by issue #24. Do not rely on it yet.`,
  );
}

/** The empty §6.1 observation an un-joined consumer honestly reports. */
export function emptyObservation(): AbstractObservation {
  return {
    state: { spec: null, documents: [], nav: { docId: null, headingId: null }, presence: [] },
    results: [],
    diagnostics: [],
  };
}

// Wire op a declared action's capability maps to — the SAME mapping the browser
// runtime dispatches through (chord-client-js/runtime.js CAPABILITIES) and the server
// authorises (server/session.ts OP_CAPABILITY). A headless consumer emits the
// identical intents; the server is the sole authority (C6).
//   entity.save    -> doc-op   (mutate a document field)
//   view.navigate  -> nav      (move the shared cursor; not authority-gated)
//   surface.promote-> spec-op  (operator-console promotion, best-effort)
// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: decision pending: drop the 'promote' entry (and the
// `case 'promote'` branch in invoke) if surface.promote is deleted.
const CAPABILITY_WIRE_OP: Record<string, 'doc-op' | 'nav' | 'promote'> = {
  'entity.save': 'doc-op',
  'view.navigate': 'nav',
  'surface.promote': 'promote',
};

// The shared spec schema (chord-runtime-js/schema.json) the isomorphic validator
// structurally checks against — the SAME artifact the browser runtime self-heals with
// and the eval gates use. Loaded once from disk (Node module; no browser fetch).
const SCHEMA: Spec = JSON.parse(
  readFileSync(new URL('../chord-runtime-js/schema.json', import.meta.url), 'utf8'),
);

/**
 * HeadlessConsumer — a conformant §13 consumer that binds the spec directly over
 * /ws (entities, actions, roles, state) WITHOUT rendering.
 *
 * Reuse contract (chord-runtime-js/* unchanged in semantics):
 *   - chord-runtime-js/store.js     — transport, join frame, authoritative `state` merge, bind
 *                           `resolve(path)`, and the additive `result` event seam.
 *   - chord-runtime-js/validator.js — isomorphic diagnostics for `observe().diagnostics`.
 */
export class HeadlessConsumer {
  readonly session: string;
  readonly actor: string;
  readonly role: string;
  readonly wsUrl: string | null;
  readonly seedRef: string | null;
  readonly token: string | null;

  // The reused browser store, driven over a Node WebSocket transport. `null` until
  // connect()/join() opens the authoritative connection.
  private _store: Store | null = null;
  // A single chronologically-ordered log of observed capability/action verdicts:
  // denied/error records arrive via the store's `result` event seam; `applied`
  // records are appended by invoke() when the server broadcasts a fresh state.
  private _results: CapabilityResult[] = [];
  private _WebSocketImpl: any;

  constructor(opts: HeadlessConsumerOpts = {}) {
    this.session = opts.session ?? 's1';
    this.actor = opts.actor ?? 'A';
    this.role = opts.role ?? 'editor';
    this.wsUrl = opts.wsUrl ?? null;
    this.seedRef = opts.seedRef ?? null;
    this.token = opts.token ?? null;
    // Node transport: the same `ws` client the framework server tests use. The
    // store is transport-injectable by design, so it drives it unchanged.
    this._WebSocketImpl = NodeWebSocket;
  }

  // ---- lifecycle (server-backed) -----------------------------------------

  /**
   * Open the /ws connection, JOIN the session (emitting the framework join frame
   * with the bound role — and `seed`/`token` only when set, byte-identical to the
   * browser client), and RESOLVE once the first authoritative `state` broadcast
   * has landed. Rejects loudly if no wsUrl is configured (there is no DOM/location
   * in Node to derive one) or the authoritative connection cannot be established —
   * the offline (C11) fallback is a browser-read path, not a headless-consumer one.
   */
  async connect(): Promise<void> {
    if (this._store) return; // idempotent: already joined
    if (this.wsUrl == null || this.wsUrl === '') {
      throw new Error(
        '[agent/consumer] connect() requires an explicit wsUrl (no DOM/location in Node)',
      );
    }
    // The store's options are inferred from chord-runtime-js/store.js (untyped JS), whose
    // null-defaulted fields (wsUrl/seedRef/token) infer a `null`-only type; the
    // cast passes the real string values without weakening this module's own types.
    const store = new Store({
      session: this.session,
      actor: this.actor,
      role: this.role,
      wsUrl: this.wsUrl,
      seedRef: this.seedRef,
      token: this.token,
      WebSocketImpl: this._WebSocketImpl,
    } as any);
    // Attach the result listener BEFORE connecting so no denied/error verdict is
    // missed. The store also keeps its own `results` buffer (unchanged).
    store.addEventListener('result', (ev: any) => {
      const r: CapabilityResult | undefined =
        (ev && ev.detail) || store.results[store.results.length - 1];
      if (r) this._results.push(r);
    });
    // Arm the first-state wait before opening the socket (the join → state
    // broadcast is async over the network; the listener must already be attached).
    const firstState = this._waitForFirstState(store);
    const online = await store.connect();
    if (!online) {
      throw new Error(
        '[agent/consumer] connect() failed: no authoritative /ws connection ' +
          '(offline fallback is a browser-read path, not a headless-consumer one)',
      );
    }
    this._store = store;
    await firstState;
  }

  /**
   * Join over the configured transport. In this profile there is no separate
   * pre-opened transport to adopt, so join() is the same authoritative
   * open-and-join as connect() — provided for the seam's adapter-path signature.
   */
  async join(): Promise<void> {
    return this.connect();
  }

  /** Close the underlying transport (test/lifecycle hygiene; additive to the seam). */
  async close(): Promise<void> {
    const ws = this._store && (this._store as any)._ws;
    if (ws) {
      try {
        ws.close();
      } catch {
        /* already closed */
      }
    }
  }

  // ---- role-scoped enumeration -------------------------------------------

  /** Entity type names in the active spec (§3.2); honest empty for an un-joined consumer. */
  listEntities(): string[] {
    const spec = this._activeSpec();
    return Array.isArray(spec.entities)
      ? spec.entities.map((e: any) => e && e.name).filter((n: any): n is string => typeof n === 'string')
      : [];
  }

  /** View names in the active spec (§3.2); honest empty for an un-joined consumer. */
  listViews(): string[] {
    const spec = this._activeSpec();
    return spec.views && typeof spec.views === 'object' ? Object.keys(spec.views) : [];
  }

  /**
   * The server-EFFECTIVE role after any §10 authentication downgrade — the role the
   * server actually bound this connection to, which can DIFFER from the self-asserted
   * `role` claim. On a tokened session a privileged claim presented WITHOUT a valid
   * token (and by a non-vouched actor) is downgraded to `watch` server-side
   * (studio/server-ext.ts `beforeJoin`, C6/§10). `watch` is the ONLY role the
   * authority excludes from presence (C14, server/session.ts `presence()`), so a
   * JOINED actor absent from the authoritative presence roster has been downgraded to
   * watch. Derived PURELY from authoritative state (no new wire frame, no client-side
   * authority) — an un-joined consumer honestly reports its claimed role.
   */
  effectiveRole(): string {
    if (!this._store) return this.role;
    const data = (this._store as any).data || {};
    const presence = Array.isArray(data.presence) ? data.presence : [];
    // A joined participant is always in presence; absence => downgraded to watch (C14).
    return presence.includes(this.actor) ? this.role : 'watch';
  }

  /**
   * Actions the bound role is offered by the active spec's role table (§3.2, §7).
   * An action is enumerable iff it is declared in `spec.actions` AND its name is
   * granted to the EFFECTIVE role (see {@link effectiveRole}) in `spec.roles[role]`.
   * In the default (baseline) session the active spec IS the baseline, so this
   * enumerates exactly the baseline actions granted to the role; after a spec-op that
   * adds/grants an action, the new action becomes enumerable without reconnecting
   * (§6.3). It reflects a §10 downgrade: a tokenless privileged claim bound to `watch`
   * enumerates `[]` (the honest, offered surface), matching the server's authority.
   * Authority is still server-enforced against the pinned baseline (C6): an enumerated
   * action may still be DENIED on invoke.
   */
  listActionsForRole(): RoleAction[] {
    const spec = this._activeSpec();
    const granted = (spec.roles && spec.roles[this.effectiveRole()]) || [];
    if (!Array.isArray(granted)) return [];
    const actions = Array.isArray(spec.actions) ? spec.actions : [];
    return actions
      .filter(
        (a: any) => a && typeof a.name === 'string' && granted.includes(a.name),
      )
      .map((a: any) => ({ name: a.name, capability: a.capability }));
  }

  // ---- binding resolution -------------------------------------------------

  /**
   * Resolve a spec bind path against session state with NO DOM (C4), delegating to
   * chord-runtime-js/store.js `resolve(path)` unchanged. `undefined` => unresolved (the
   * runtime would emit a missing-binding diagnostic). Honest `undefined` when
   * un-joined.
   */
  resolve(path: string): unknown {
    return this._store ? this._store.resolve(path) : undefined;
  }

  // ---- mutating intent (server-backed) -----------------------------------

  /**
   * Invoke a declared action by emitting the existing §5 capability intent for its
   * capability (the SAME wire op the browser runtime dispatches). The server
   * applies or DENIES it against the pinned baseline policy identically to the
   * browser client (C6). The returned verdict is derived from the authoritative
   * response — a fresh `state` broadcast (`applied`) or a `denied`/`error` frame —
   * so the effect is proven by an observed state transition (§6.3), NEVER by the
   * call returning. Local state is never mutated by this client.
   *
   * `target` shape by capability:
   *   entity.save    -> { docId?, patch }   (docId defaults to the active document)
   *   view.navigate  -> { docId?, headingId? }
   *   surface.promote-> { variantId }
   */
  async invoke(action: string, target?: unknown): Promise<CapabilityResult> {
    const store = this._requireStore('invoke');
    const spec = this._activeSpec();
    const decl = (Array.isArray(spec.actions) ? spec.actions : []).find(
      (a: any) => a && a.name === action,
    );
    if (!decl) {
      // No such action in the active spec — an honest error result (recorded so it
      // is observable), never a fabricated success.
      return this._recordLocal({ t: 'error', op: 'action', reason: `unknown-action:${action}` });
    }
    const cap: string = decl.capability;
    const wireOp = CAPABILITY_WIRE_OP[cap];
    if (!wireOp) {
      // A declared action whose capability has no framework wire op (e.g. the
      // studio.* capabilities have no core /ws frame). Report honestly.
      return this._recordLocal({
        t: 'error',
        op: 'action',
        capability: cap,
        reason: `no-headless-wire-op:${cap}`,
      });
    }

    const t = target as any;
    // Arm the verdict wait BEFORE sending, so a fast authoritative response is not
    // missed between send and listen.
    const verdict = this._nextVerdict(cap);
    switch (wireOp) {
      case 'doc-op': {
        const docId =
          (t && typeof t.docId === 'string' && t.docId) ||
          (store.activeDocument() && store.activeDocument().id) ||
          null;
        const patch = t && t.patch && typeof t.patch === 'object' ? t.patch : {};
        store.sendDocOp(docId, patch);
        break;
      }
      case 'nav': {
        const docId = t && typeof t.docId === 'string' ? t.docId : null;
        const headingId = t && typeof t.headingId === 'string' ? t.headingId : null;
        store.sendNav(docId, headingId);
        break;
      }
      // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) REMOVE: decision pending: this branch dies with
      // surface.promote unless the capability gains a wire operation.
      case 'promote': {
        const variantId = t && (t.variantId ?? t.id);
        store.sendPromote(variantId);
        break;
      }
    }
    return verdict;
  }

  // ---- observation (§6.1 abstract shape) ---------------------------------

  /**
   * Report the protocol §6.1 abstract observation: state snapshot + capability
   * results + validator diagnostics, with NO §6.2 web surface members. An
   * un-joined consumer honestly reports the empty observation.
   */
  observe(): AbstractObservation {
    if (!this._store) return emptyObservation();
    const store = this._store;
    const spec: Spec | null = store.spec ?? null;
    const data = (store as any).data || {};
    const state: StateSnapshot = {
      spec,
      documents: Array.isArray(data.documents) ? data.documents : [],
      nav: data.nav || { docId: null, headingId: null },
      presence: Array.isArray(data.presence) ? data.presence : [],
    };
    return {
      state,
      results: this._results.slice(),
      diagnostics: this._diagnose(spec),
    };
  }

  // ---- internals ----------------------------------------------------------

  /** The active spec (from the last authoritative broadcast), or `{}` when un-joined. */
  private _activeSpec(): Spec {
    return (this._store && this._store.spec) || {};
  }

  private _requireStore(method: string): Store {
    if (!this._store) {
      throw new Error(
        `[agent/consumer] HeadlessConsumer.${method}() requires connect()/join() first`,
      );
    }
    return this._store;
  }

  /** Append a locally-observed verdict to the results log and return it. */
  private _recordLocal(result: CapabilityResult): CapabilityResult {
    this._results.push(result);
    return result;
  }

  /**
   * Run the isomorphic validator over a spec and return its §6.1 diagnostics,
   * normalised to the {kind, message, path?} triple. `null` spec => no diagnostics.
   */
  private _diagnose(spec: Spec | null): Diagnostic[] {
    if (!spec) return [];
    const { diagnostics } = validateSpec(spec, { schema: SCHEMA, registry });
    return (diagnostics || []).map((d: any) => {
      const out: Diagnostic = { kind: d.kind, message: d.message };
      if (d.path !== undefined) out.path = d.path;
      return out;
    });
  }

  /**
   * Resolve on the FIRST authoritative state (the join → `state` broadcast merged
   * into the store). Rejects on timeout so a silent no-connection never masquerades
   * as a healthy join (loud, never silent).
   */
  private _waitForFirstState(store: Store, timeoutMs = 5000): Promise<void> {
    return new Promise((resolve, reject) => {
      if (store.spec) return resolve();
      const onChange = () => {
        if (store.spec) {
          cleanup();
          resolve();
        }
      };
      const timer = setTimeout(() => {
        cleanup();
        reject(new Error('[agent/consumer] timed out waiting for first authoritative state'));
      }, timeoutMs);
      const cleanup = () => {
        clearTimeout(timer);
        store.removeEventListener('change', onChange);
      };
      store.addEventListener('change', onChange);
    });
  }

  /**
   * Resolve on the next authoritative verdict after an emitted op: a `denied`/
   * `error` result (via the store `result` seam) OR a fresh `state` broadcast
   * (whose arrival is the §6.3 evidence the op was applied). Rejects on timeout.
   */
  private _nextVerdict(capability: string, timeoutMs = 5000): Promise<CapabilityResult> {
    const store = this._requireStore('invoke');
    return new Promise((resolve, reject) => {
      const onResult = (ev: any) => {
        const r: CapabilityResult =
          (ev && ev.detail) || store.results[store.results.length - 1];
        cleanup();
        resolve(r);
      };
      const onChange = () => {
        // A fresh authoritative broadcast = the op landed (§6.3). Record an
        // `applied` verdict so it is observable alongside denials.
        const applied: CapabilityResult = { t: 'applied', capability };
        this._results.push(applied);
        cleanup();
        resolve(applied);
      };
      const timer = setTimeout(() => {
        cleanup();
        reject(
          new Error('[agent/consumer] timed out waiting for the authoritative op verdict'),
        );
      }, timeoutMs);
      const cleanup = () => {
        clearTimeout(timer);
        store.removeEventListener('result', onResult);
        store.removeEventListener('change', onChange);
      };
      store.addEventListener('result', onResult);
      store.addEventListener('change', onChange);
    });
  }
}

export default HeadlessConsumer;
