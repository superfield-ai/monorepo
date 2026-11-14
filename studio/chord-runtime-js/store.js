// chord-runtime-js/store.js — in-browser shared-state client (protocol §8, C6, C11).
//
// Relocated here (issue #74, retiring the Lit client's directory) as the
// framework-neutral shared home for chord-client-js/runtime.js (browser ESM) and
// agent/consumer.ts (Node) — see chord/REFACTOR-PLAN.md D7. Byte-identical semantics
// to the module this replaces (formerly this same filename under the retired
// directory).
//
// Connects to the authoritative server over WebSocket and speaks the §5 wire
// protocol (join / doc-op / spec-op / nav -> state). The server is the SOLE
// authority (C6): clients send intents, the server applies and broadcasts a fresh
// `state` to every actor in the session. That broadcast is what makes Agent A's
// new surface (and nav) appear for Agent B.
//
// The store is a reactive source the runtime binds to: it is an EventTarget that
// fires a "change" event whenever state updates. It exposes `resolve(path)` so the
// binding engine can map a spec `bind` (e.g. "Document.headings", "session.summary")
// onto REAL data (C4) — never inline values.
//
// Offline (C11): if the socket cannot be established, the store falls back to the
// deterministic seed data (spec/seed.json) and a default spec (spec/baseline.json)
// and renders READ-ONLY. Mutating ops that require coordination are refused while
// offline (no offline write/merge — out of scope, PRD §9). Local view-navigation
// (nav) is still applied optimistically because it is read/view state.

const CONNECT_TIMEOUT_MS = 1500;

function wsUrlFromLocation(explicit) {
  if (explicit) return explicit;
  if (typeof location === 'undefined') return 'ws://localhost/';
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  // The server attaches its WS endpoint to the same origin (HTTP upgrade) at the
  // `/ws` path (see server/index.js — only `/ws` upgrades are accepted).
  // Override with ?ws=<url> if the server uses a distinct path/host.
  return `${proto}//${location.host}/ws`;
}

export class Store extends EventTarget {
  constructor({
    session = 's1',
    actor = 'A',
    role = 'editor',
    wsUrl = null,
    // `seedRef` is the version-of-record fixture that seeds THIS session's active
    // spec on the server (the `seed` join field, protocol §8.1 / isomorphic sessions §8). It
    // is distinct from `seedUrl` below (the OFFLINE fallback DATA url): seedRef picks
    // which published fixture the live session opens on; seedUrl is only fetched when
    // the socket cannot be established. First joiner pins it; default 'baseline'.
    seedRef = null,
    // The per-session token that gates a privileged (editor/operator) role on a
    // tokened session (§10). A tokenless privileged claim is downgraded to `watch` by
    // the studio ext's beforeJoin; watch/viewer roles need none. Sent only when set,
    // so an un-tokened session (and the framework default) is byte-identical.
    token = null,
    // The one-time vouch secret the studio's OWN agent joins with instead of the token. Sent only
    // when set (join frame `vouch`), so every other join frame is unchanged.
    vouch = null,
    // The app-signed join ticket (frames.md §4.1.1). A server that verifies tickets binds the role the ticket
    // carries and ignores `role`, so a join with a ticket sends no `role`. Absent, the join frame is unchanged.
    ticket = null,
    specUrl = '/fixtures/baseline.json',
    seedUrl = '/fixtures/seed.json',
    WebSocketImpl = typeof WebSocket !== 'undefined' ? WebSocket : null,
  } = {}) {
    super();
    this.session = session;
    this.actor = actor;
    this.role = role;
    this.seedRef = seedRef;
    this.token = token;
    this.vouch = vouch;
    this.ticket = ticket;
    this.wsUrl = wsUrlFromLocation(wsUrl);
    this.specUrl = specUrl;
    this.seedUrl = seedUrl;
    this._WebSocket = WebSocketImpl;

    this.online = false;
    this.readOnly = true; // becomes false once we have an authoritative connection
    this.spec = null;
    // `data` is the session-scoped state: documents/nav/presence from the server,
    // merged over any seed-provided collections (variants/grades/summary/tasks).
    this.data = { documents: [], nav: { docId: null, headingId: null }, presence: [] };
    this._ws = null;

    // Agent-native profiles seam (issue #30, scout stub for #24). The store's ONLY
    // surfacing of a server verdict on a mutating op has historically been a
    // `console.warn` in `_onMessage` — invisible to a non-browser consumer. This
    // additive buffer records each observed capability/action RESULT ({t:'denied'|
    // 'error', op, reason}) so a headless consumer (agent/consumer.ts) can read it
    // into its §6.1 `observe().results` WITHOUT a console. It is purely additive:
    // the existing `console.warn` stays, the state getter is unchanged, and the
    // browser and offline (C11) paths are byte-identical — a browser page that
    // never reads `results` behaves exactly as before. #24 hardens this into the
    // real observation-results surface.
    this.results = [];
  }

  // ---- lifecycle ---------------------------------------------------------

  async connect() {
    const ok = await this._openSocket().catch(() => false);
    if (!ok) await this._goOffline();
    return this.online;
  }

  _openSocket() {
    return new Promise((resolve) => {
      if (!this._WebSocket) return resolve(false);
      let settled = false;
      let ws;
      try {
        ws = new this._WebSocket(this.wsUrl);
      } catch {
        return resolve(false);
      }
      const timer = setTimeout(() => {
        if (!settled) {
          settled = true;
          try { ws.close(); } catch { /* ignore */ }
          resolve(false);
        }
      }, CONNECT_TIMEOUT_MS);

      ws.addEventListener('open', () => {
        this._ws = ws;
        this.online = true;
        this.readOnly = false;
        // Include `seed`/`token` only when set: the server treats an absent seed as
        // 'baseline' and an absent token as "no token presented", so the framework
        // default join frame is unchanged (protocol §8.1). token gates the privileged
        // role; seed pins the version of record for the FIRST joiner of the session.
        const joinFrame = { t: 'join', session: this.session, actor: this.actor };
        if (this.ticket != null && this.ticket !== '') joinFrame.ticket = this.ticket;
        else joinFrame.role = this.role;
        if (this.seedRef != null && this.seedRef !== '') joinFrame.seed = this.seedRef;
        if (this.token != null && this.token !== '') joinFrame.token = this.token;
        // The agent's one-time vouch secret rides the join frame beside the token, never the URL query.
        if (this.vouch != null && this.vouch !== '') joinFrame.vouch = this.vouch;
        this._send(joinFrame);
        if (!settled) { settled = true; clearTimeout(timer); resolve(true); }
      });
      ws.addEventListener('message', (ev) => this._onMessage(ev));
      ws.addEventListener('error', () => {
        if (!settled) { settled = true; clearTimeout(timer); resolve(false); }
      });
      ws.addEventListener('close', () => {
        this.online = false;
        this.readOnly = true;
        this._ws = null;
        if (!settled) { settled = true; clearTimeout(timer); resolve(false); }
      });
    });
  }

  // dev-scout #31 seam (offline read, #28 / C11): this live-fetch fallback is the
  // extension point for the last-known state-snapshot mechanism. RESOLVED decision
  // (see examples/operator-console/SEAMS.md, mirrored on issue #28): #28 persists
  // the last WS state frame as a synthetic Response in a versioned Cache API bucket
  // (stale-while-revalidate) and, when genuinely offline, serves the last full state
  // frame — not just spec+seed — so bound data renders read-only (architecture §2
  // caching row). No behaviour change here; this comment reserves the seam.
  async _goOffline() {
    this.online = false;
    this.readOnly = true;
    let seed = {};
    let spec = null;
    try {
      if (typeof fetch === 'function') {
        seed = await fetch(this.seedUrl).then((r) => r.json());
      }
    } catch { /* seed optional */ }
    try {
      if (typeof fetch === 'function') {
        spec = await fetch(this.specUrl).then((r) => r.json());
      }
    } catch { /* spec optional */ }
    this._mergeState({ ...seed }, spec);
  }

  _onMessage(ev) {
    let msg;
    try {
      msg = JSON.parse(typeof ev.data === 'string' ? ev.data : ev.data.toString());
    } catch {
      return;
    }
    if (!msg || typeof msg !== 'object') return;
    if (msg.t === 'state') {
      this._mergeState(msg, msg.spec);
    } else if (msg.t === 'denied') {
      // Authority refused the op (C6). Surface but do not mutate local state.
      if (typeof console !== 'undefined') console.warn('[store] op denied:', msg.reason);
      // Additive #30 seam: also record the verdict as an observable result and
      // emit a `result` event, so a non-console (headless) consumer can observe
      // the denial (§6.1 observe().results). Behaviour-preserving — the warn above
      // is unchanged and local state is untouched.
      this._recordResult({ t: 'denied', op: msg.op, reason: msg.reason });
    } else if (msg.t === 'error') {
      // A malformed op verdict (unknown-op / bad-spec / bad-patch, §5). Recorded
      // for the same headless-consumer seam; no console noise is added (the MVP
      // browser path never surfaced these, so we stay byte-identical there).
      this._recordResult({ t: 'error', op: msg.op, reason: msg.reason });
    }
  }

  // Additive #30 seam: append a capability/action result and fire a `result`
  // event on this EventTarget. A headless consumer (agent/consumer.ts, #24) reads
  // `this.results` into its §6.1 observation; a browser page that ignores the
  // event and the buffer is unaffected (behaviour-preserving).
  _recordResult(result) {
    this.results.push(result);
    const EventCtor = typeof CustomEvent !== 'undefined' ? CustomEvent : Event;
    const ev = EventCtor === Event
      ? new Event('result')
      : new CustomEvent('result', { detail: result });
    this.dispatchEvent(ev);
  }

  // Merge an incoming state frame (or seed) into the session-scoped data.
  // Server-authoritative keys win; seed-only collections persist if not present.
  _mergeState(frame, spec) {
    const next = { ...this.data };
    if (Array.isArray(frame.documents)) next.documents = frame.documents;
    if (frame.nav && typeof frame.nav === 'object') next.nav = frame.nav;
    if (Array.isArray(frame.presence)) next.presence = frame.presence;
    // seed / console collections
    for (const k of ['variants', 'grades', 'summary', 'tasks']) {
      if (frame[k] !== undefined) next[k] = frame[k];
    }
    if (!next.nav) next.nav = { docId: null, headingId: null };
    this.data = next;
    if (spec && typeof spec === 'object') this.spec = spec;
    this._emitChange();
  }

  _emitChange() {
    this.dispatchEvent(new Event('change'));
  }

  _send(obj) {
    if (this._ws && this.online) {
      try { this._ws.send(JSON.stringify(obj)); return true; } catch { /* fallthrough */ }
    }
    return false;
  }

  // ---- snapshot / binding resolution ------------------------------------

  // The combined session view the binding engine reads from.
  sessionView() {
    return {
      documents: this.data.documents || [],
      nav: this.data.nav || { docId: null, headingId: null },
      presence: this.data.presence || [],
      variants: this.data.variants,
      grades: this.data.grades,
      summary: this.data.summary,
      tasks: this.data.tasks,
    };
  }

  activeDocument() {
    const docs = this.data.documents || [];
    const navId = this.data.nav && this.data.nav.docId;
    return docs.find((d) => d && d.id === navId) || docs[0] || null;
  }

  // Resolve a spec bind path (C4). Root "session" -> session view; an entity
  // name -> the active instance of that entity (Document is nav-selected).
  // Returns `undefined` when unresolved => runtime emits missing-binding.
  resolve(path) {
    if (typeof path !== 'string' || !path) return undefined;
    const segs = path.split('.');
    const root = segs[0];
    let base;
    if (root === 'session') {
      base = this.sessionView();
    } else if (root === 'Document') {
      base = this.activeDocument();
    } else {
      // generic entity: active instance = first item of a same-named session
      // collection if one exists; otherwise unresolved.
      const coll = this.sessionView()[root.toLowerCase() + 's'];
      base = Array.isArray(coll) ? coll[0] : undefined;
    }
    let cur = base;
    for (let i = 1; i < segs.length; i++) {
      if (cur == null) return undefined;
      cur = cur[segs[i]];
    }
    return cur;
  }

  get state() {
    return {
      spec: this.spec,
      documents: this.data.documents || [],
      nav: this.data.nav || { docId: null, headingId: null },
      presence: this.data.presence || [],
      variants: this.data.variants,
      grades: this.data.grades,
      summary: this.data.summary,
      online: this.online,
      readOnly: this.readOnly,
    };
  }

  // ---- mutating intents (C6: server is authority) -----------------------

  sendDocOp(docId, patch) {
    if (this.readOnly) { this._warnOffline('doc-op'); return false; }
    return this._send({ t: 'doc-op', session: this.session, docId, patch });
  }

  sendSpecOp(spec) {
    if (this.readOnly) { this._warnOffline('spec-op'); return false; }
    return this._send({ t: 'spec-op', session: this.session, spec });
  }

  // Navigation is view/cursor state. Apply optimistically (read/view, allowed
  // offline per C11) AND forward to the server when online so it propagates to
  // other actors and is reconciled by the authoritative broadcast.
  sendNav(docId, headingId) {
    const nextDoc = docId != null ? docId : (this.data.nav && this.data.nav.docId) || null;
    this.data = { ...this.data, nav: { docId: nextDoc, headingId: headingId ?? null } };
    this._emitChange();
    if (this.online) {
      this._send({ t: 'nav', session: this.session, docId: nextDoc, headingId: headingId ?? null });
    }
    return true;
  }

  // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) REMOVE: decision pending: this sends a spec-op with
  // `promote` and no `spec`, which both servers answer `bad-spec` or `denied` (SUITE-13); delete sendPromote with the
  // `surface.promote` capability, or define a wire operation for it in chord/frames.md and both servers.
  // Operator Console promotion. No dedicated wire frame in the MVP protocol;
  // forwarded best-effort when online, otherwise a no-op (whitelisted capability,
  // so it never produces a diagnostic).
  sendPromote(variantId) {
    if (this.online) this._send({ t: 'spec-op', session: this.session, promote: variantId });
    else if (typeof console !== 'undefined') console.info('[store] promote (offline no-op):', variantId);
    return true;
  }

  _warnOffline(op) {
    if (typeof console !== 'undefined') {
      console.warn(`[store] ${op} refused: offline/read-only (C11 — no offline write)`);
    }
  }
}

export default Store;
