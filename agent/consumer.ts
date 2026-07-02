// agent/consumer.ts — the canonical headless agent-consumer seam (dev-scout stub).
//
// SCOUT STUB (issue #30). This file declares the CANONICAL `HeadlessConsumer`
// surface for the "Agent-native profiles" phase without implementing any real
// bind resolution, action invocation, or observation assembly. Two downstream
// issues bind to this seam:
//
//   - #24 (headless agent-consumer client) IMPLEMENTS these methods against the
//     real server core over /ws (fabric/store.js + fabric/validator.js reused
//     unchanged in semantics). It owns the method bodies replaced here.
//   - #25 (MCP profile server) ADAPTS this surface: its `observe` tool returns
//     the same §6.1 `AbstractObservation` shape, and its `apply-action` /
//     `emit-spec` tools route through the same capability-intent path. #25 must
//     NOT re-define a second observation/invoke shape — it consumes this one.
//
// Stubbing this seam first is what lets #24 and #25 run in parallel: the shared
// agent-binding contract (types + method signatures) is fixed here, so neither
// issue can drift into a divergent §6.1 observation shape or a duplicate binding.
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
//   - docs/protocol.md §13   — the headless / agent-consumer profile row (#24's
//                              disjoint edit slot) and the MCP profile row (#25's).
//   - CONTRACTS.md §5/§6, C6 — the /ws frame protocol and the authority boundary.
//
// This module is PURE type/skeleton declaration: it performs NO network I/O and
// changes NO runtime behaviour (dev-scout invariant). Methods that would require
// a live server (connect/join/invoke) throw the loud `stubNotImplemented`
// sentinel rather than silently succeeding (C8 / loud-skip ethos); read-shaped
// methods return their honest empty value for an un-joined consumer.

// The domain spec is untrusted dynamic JSON — typed loosely (CONTRACTS §5, as in
// server/session.ts and agent/driver.ts).
type Spec = Record<string, any>;

/**
 * A shared-validator diagnostic (docs/protocol.md §5 / §6.1). The exact
 * `{ kind, message, path }` triple fabric/validator.js emits, plus any captured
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
 * — see the additive `result` event seam in fabric/store.js. A result is evidence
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
 * by the frozen baseline policy — the same authority floor the server enforces.
 */
export interface RoleAction {
  name: string;
  capability: string;
}

/** Options for constructing a headless consumer (mirrors the fabric/store.js join fields). */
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
 * The loud sentinel a scout stub method throws instead of silently returning a
 * fabricated success. Downstream #24 replaces these bodies; until then any caller
 * fails visibly rather than trusting a no-op (C8, "exit 0 ≠ done").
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

/**
 * HeadlessConsumer — a conformant §13 consumer that binds the spec directly over
 * /ws (entities, actions, roles, state) WITHOUT rendering. This is the canonical
 * seam; the bodies below are scout stubs (issue #30). Issue #24 implements them
 * against the real server core; issue #25 adapts this surface for MCP.
 *
 * Reuse contract (unchanged in semantics by #24):
 *   - fabric/store.js  — transport, join frame, authoritative `state` merge, bind
 *                        `resolve(path)`, and the additive `result` event seam.
 *   - fabric/validator.js — isomorphic diagnostics for `observe().diagnostics`.
 */
export class HeadlessConsumer {
  readonly session: string;
  readonly actor: string;
  readonly role: string;
  readonly wsUrl: string | null;
  readonly seedRef: string | null;
  readonly token: string | null;

  constructor(opts: HeadlessConsumerOpts = {}) {
    this.session = opts.session ?? 's1';
    this.actor = opts.actor ?? 'A';
    this.role = opts.role ?? 'editor';
    this.wsUrl = opts.wsUrl ?? null;
    this.seedRef = opts.seedRef ?? null;
    this.token = opts.token ?? null;
  }

  // ---- lifecycle (server-backed — owned by #24) --------------------------

  /** Open the /ws connection and join the session (emits the framework join frame). */
  connect(): Promise<void> {
    throw stubNotImplemented('connect');
  }

  /** Join an already-open transport (test/adapter path). */
  join(): Promise<void> {
    throw stubNotImplemented('join');
  }

  // ---- role-scoped enumeration (honest empty for an un-joined consumer) ---

  /** Entity type names enumerable to the bound role in the active spec (§3.2). */
  listEntities(): string[] {
    return [];
  }

  /** View names enumerable to the bound role in the active spec (§3.2). */
  listViews(): string[] {
    return [];
  }

  /** Actions the bound role is GRANTED by the frozen baseline policy (§7, C6). */
  listActionsForRole(): RoleAction[] {
    return [];
  }

  // ---- binding resolution (honest unresolved for an un-joined consumer) ---

  /**
   * Resolve a spec bind path against session state with NO DOM (C4) — the same
   * contract fabric/store.js `resolve(path)` satisfies. `undefined` => unresolved
   * (the runtime would emit a missing-binding diagnostic).
   */
  resolve(_path: string): unknown {
    return undefined;
  }

  // ---- mutating intent (server-backed — owned by #24) --------------------

  /**
   * Invoke a granted action by emitting the existing §5 capability intent. The
   * server applies or DENIES it against the pinned baseline policy identically to
   * the browser client (C6); the effect is proven only by the subsequent
   * authoritative state broadcast (§6.3), never by this call returning.
   */
  invoke(_action: string, _target?: unknown): Promise<CapabilityResult> {
    throw stubNotImplemented('invoke');
  }

  // ---- observation (§6.1 abstract shape) ---------------------------------

  /**
   * Report the protocol §6.1 abstract observation: state snapshot + capability
   * results + validator diagnostics, with NO §6.2 web surface members. An
   * un-joined consumer honestly reports the empty observation.
   */
  observe(): AbstractObservation {
    return emptyObservation();
  }
}

export default HeadlessConsumer;
