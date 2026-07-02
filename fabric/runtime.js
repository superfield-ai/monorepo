// fabric/runtime.js — the app shell (protocol §3/§3.4, constraints C1-C13).
//
// Responsibilities:
//  - boot: read ?session&actor&role, create the shared Store, fetch the schema.
//  - self-heal (C9): validate -> at most ONE repair attempt -> else fall back to a
//    polymorphic data-table over the raw bound data. NEVER a blank box / crash.
//  - compile the active surface (desktop/mobile per viewport, C12) into registered
//    primitives; resolve every node.bind against REAL store data (C4); an
//    unresolved bind -> missing-binding diagnostic + a safe placeholder (C3).
//  - dispatch actions via NAMED capabilities only (C2).
//  - memoize identical spec intent (C10) so business UIs don't reshuffle.
//  - publish diagnostics + console errors to window.__SF_DIAGNOSTICS__ (the harness
//    reads this); expose window.__SF_STORE__ / window.__SF_RUNTIME__ for journeys.
import { validateSpec } from './validator.js';
import * as registry from './registry.js';
import { RUNTIME_VERSION } from './compat.js';
import { Store } from './store.js';
import './primitives/index.js';

const MEMO_LIMIT = 32;

// ---- console / error capture (published alongside diagnostics) -------------
const consoleErrors = [];
function installErrorCapture() {
  if (typeof window === 'undefined') return;
  const orig = console.error;
  console.error = (...args) => {
    consoleErrors.push({ kind: 'console-error', message: args.map(String).join(' '), path: '' });
    orig.apply(console, args);
  };
  window.addEventListener('error', (e) => {
    consoleErrors.push({ kind: 'console-error', message: String(e.message || e.error), path: '' });
  });
  window.addEventListener('unhandledrejection', (e) => {
    consoleErrors.push({ kind: 'console-error', message: String(e.reason), path: '' });
  });
}

function stableHash(obj) {
  try { return JSON.stringify(obj); } catch { return String(Math.random()); }
}

// ---- named capability implementations (C2: the ONLY place behavior lives) ---
const CAPABILITIES = {
  'entity.save': (payload, ctx) => {
    const doc = ctx.store.activeDocument();
    if (!doc) return;
    const body = ctx.runtime.working[doc.id] ?? doc.body;
    ctx.store.sendDocOp(doc.id, { body });
  },
  'view.navigate': (payload, ctx) => {
    const doc = ctx.store.activeDocument();
    const headingId = (payload && (payload.id ?? payload.headingId)) ?? null;
    ctx.store.sendNav(doc ? doc.id : null, headingId);
  },
  'surface.promote': (payload, ctx) => {
    const id = payload && (payload.id ?? payload.variantId);
    ctx.store.sendPromote(id);
  },
};

export class Runtime {
  constructor({ store, schema, mount }) {
    this.store = store;
    this.schema = schema;
    this.mountEl = mount;
    this.working = {};            // working editor copies, keyed by doc id
    this._memo = new Map();       // specHash|viewport -> { effSpec, surface, diagnostics, mode }
    this._mountedKey = null;
    this._bindEls = [];           // [{ el, path }] for in-place refresh
    this._navEls = [];            // outline/preview/editor to update on nav change
    this.renderCount = 0;
    this.lastMode = 'valid';
    this._scheduled = false;
  }

  start() {
    this.store.addEventListener('change', () => this.schedule());
    this.mountEl.addEventListener('sf-input', (e) => {
      const doc = this.store.activeDocument();
      if (doc) this.working[doc.id] = e.detail.value;
    });
    this.schedule();
  }

  schedule() {
    if (this._scheduled) return;
    this._scheduled = true;
    const run = () => { this._scheduled = false; this.render(); };
    if (typeof queueMicrotask === 'function') queueMicrotask(run);
    else Promise.resolve().then(run);
  }

  viewport() {
    if (typeof matchMedia === 'function' && matchMedia('(max-width: 720px)').matches) return 'mobile';
    return 'desktop';
  }

  // ---- self-heal (C9) ------------------------------------------------------
  selfHeal(spec) {
    const v1 = validateSpec(spec, { schema: this.schema, registry });
    if (v1.ok) return { effSpec: spec, diagnostics: v1.diagnostics, mode: 'valid' };

    const repaired = this.repair(spec);
    const v2 = validateSpec(repaired, { schema: this.schema, registry });
    if (v2.ok) return { effSpec: repaired, diagnostics: v2.diagnostics, mode: 'repaired' };

    const fb = this.fallbackSpec(spec);
    const v3 = validateSpec(fb, { schema: this.schema, registry });
    // Surface the ORIGINAL problems (so the harness sees why we degraded) plus any
    // residual fallback diagnostics.
    return { effSpec: fb, diagnostics: [...v1.diagnostics, ...v3.diagnostics], mode: 'fallback' };
  }

  // One bounded, deterministic repair: strip banned logic keys, drop dangling
  // action/rowAction refs and invalid binds. Deliberately does NOT invent
  // components, so a structurally-broken spec falls through to the data-table
  // fallback rather than being silently "fixed" into something meaningless.
  repair(spec) {
    const BANNED = new Set(['if', 'cond', 'condition', 'loop', 'for', 'each', 'while',
      'when', 'then', 'else', 'switch', 'case', 'expr', 'expression', 'script',
      'eval', 'compute', 'fn', 'exec']);
    let clone;
    try { clone = JSON.parse(JSON.stringify(spec)); } catch { return spec; }
    const entityNames = Array.isArray(clone.entities) ? clone.entities.map((e) => e && e.name) : [];
    const bindRoots = new Set([...entityNames, 'session']);
    const actionRefs = new Set(['open']);
    if (Array.isArray(clone.actions)) for (const a of clone.actions) if (a && a.name) actionRefs.add(a.name);

    const walk = (node) => {
      if (!node || typeof node !== 'object') return;
      for (const k of Object.keys(node)) if (BANNED.has(k)) delete node[k];
      if (node.props && typeof node.props === 'object') {
        for (const k of Object.keys(node.props)) if (BANNED.has(k)) delete node.props[k];
        if (typeof node.props.rowAction === 'string' && !actionRefs.has(node.props.rowAction)) {
          delete node.props.rowAction;
        }
      }
      if (typeof node.action === 'string' && !actionRefs.has(node.action)) delete node.action;
      if (typeof node.bind === 'string' && !bindRoots.has(node.bind.split('.')[0])) delete node.bind;
      if (Array.isArray(node.children)) node.children.forEach(walk);
    };
    if (clone.surfaces) { walk(clone.surfaces.desktop); walk(clone.surfaces.mobile); }
    return clone;
  }

  // Polymorphic default (C9): a data-table over the best resolvable data.
  fallbackSpec(spec) {
    const candidatePaths = [];
    const collect = (node) => {
      if (!node || typeof node !== 'object') return;
      if (typeof node.bind === 'string') candidatePaths.push(node.bind);
      if (Array.isArray(node.children)) node.children.forEach(collect);
    };
    if (spec && spec.surfaces) { collect(spec.surfaces.desktop); collect(spec.surfaces.mobile); }
    let bind = candidatePaths.find((p) => {
      const v = this.store.resolve(p);
      return Array.isArray(v) || (v && typeof v === 'object');
    }) || 'session.documents';

    const entities = spec && Array.isArray(spec.entities) && spec.entities.length
      ? spec.entities
      : [{ name: 'Item', fields: [{ name: 'id', type: 'id' }] }];

    return {
      name: (spec && spec.name) || 'fallback',
      runtimeVersion: RUNTIME_VERSION,
      entities,
      surfaces: {
        desktop: {
          component: 'stack',
          props: { direction: 'column', gap: 'md' },
          children: [
            { component: 'heading', props: { text: 'Fallback view', level: 2 } },
            { component: 'text', props: { text: 'The requested surface was invalid; showing the raw data.', muted: true } },
            { component: 'data-table', bind, props: { label: 'Raw data' } },
          ],
        },
      },
    };
  }

  // ---- compile (binding engine + action wiring) ----------------------------
  compile(node, dyn) {
    if (!node || typeof node !== 'object') return this.placeholder('invalid node', 'schema');
    const name = node.component;
    if (!registry.hasComponent(name)) {
      dyn.push({ kind: 'unknown-component', path: 'surface', message: `unknown component "${name}"` });
      return this.placeholder(`unknown component: ${name}`, 'unknown-component');
    }
    const el = document.createElement(registry.tagFor(name));
    el.props = node.props || {};
    el.onAction = (n, p) => this.dispatch(n, p);

    if (typeof node.bind === 'string') {
      const val = this.store.resolve(node.bind);
      if (val === undefined) {
        dyn.push({ kind: 'missing-binding', path: node.bind, message: `unresolved binding: ${node.bind}` });
        return this.placeholder(`missing binding: ${node.bind}`, 'missing-binding');
      }
      el.value = val;
      this._bindEls.push({ el, path: node.bind });
    }
    if (typeof node.action === 'string') el.action = node.action;

    if (name === 'outline' || name === 'markdown-preview' || name === 'markdown-editor') {
      this._navEls.push(el);
      this._applyNav(el);
    }

    if (Array.isArray(node.children)) {
      for (const child of node.children) el.appendChild(this.compile(child, dyn));
    }
    return el;
  }

  placeholder(message, kind) {
    const el = document.createElement('sf-placeholder');
    el.props = { message, kind };
    return el;
  }

  _applyNav(el) {
    const nav = this.store.state.nav || {};
    el.activeHeading = nav.headingId ?? null;
    const doc = this.store.activeDocument();
    el.headings = (doc && doc.headings) || [];
  }

  // ---- action dispatch (C2: named capabilities only) -----------------------
  dispatch(name, payload) {
    if (registry.isNavIntent(name)) {            // e.g. "open": pure nav intent
      const id = payload && (payload.id ?? payload.docId);
      this.store.sendNav(id, null);
      return;
    }
    const spec = this.store.spec || {};
    const action = (spec.actions || []).find((a) => a.name === name);
    if (!action) {
      this._pushDynamic({ kind: 'unknown-capability', path: `action.${name}`, message: `unresolved action: ${name}` });
      return;
    }
    if (!registry.hasCapability(action.capability)) {
      this._pushDynamic({ kind: 'unknown-capability', path: `action.${name}`, message: `unknown capability: ${action.capability}` });
      return;
    }
    const impl = CAPABILITIES[action.capability];
    if (!impl) {
      this._pushDynamic({ kind: 'unknown-capability', path: `action.${name}`, message: `no implementation for capability: ${action.capability}` });
      return;
    }
    impl(payload, { store: this.store, runtime: this, spec, action });
  }

  _pushDynamic(d) {
    const list = (typeof window !== 'undefined' && window.__SF_DIAGNOSTICS__) || [];
    list.push(d);
    if (typeof window !== 'undefined') window.__SF_DIAGNOSTICS__ = list;
  }

  // ---- render --------------------------------------------------------------
  render() {
    this.renderCount += 1;
    const spec = this.store.spec;
    const viewport = this.viewport();

    if (!spec) {
      // No spec yet (still connecting). Show a placeholder, never a blank box.
      if (this._mountedKey !== '__empty__') {
        this.mountEl.replaceChildren(this.placeholder('Loading application…', 'schema'));
        this._mountedKey = '__empty__';
      }
      this.publish([]);
      return;
    }

    const key = `${stableHash(spec)}|${viewport}`;

    // C10: identical intent => reuse the healed/compiled decision; only refresh
    // bound data in place so the UI does not reshuffle.
    if (key === this._mountedKey) {
      this.refreshBindings();
      this.publish(this._memo.get(key)?.diagnostics || []);
      return;
    }

    let memo = this._memo.get(key);
    if (!memo) {
      const heal = this.selfHeal(spec);
      const surface = this.pickSurface(heal.effSpec, viewport);
      memo = { effSpec: heal.effSpec, surface, diagnostics: heal.diagnostics, mode: heal.mode };
      this._memo.set(key, memo);
      if (this._memo.size > MEMO_LIMIT) this._memo.delete(this._memo.keys().next().value);
    }

    this.lastMode = memo.mode;
    this._bindEls = [];
    this._navEls = [];
    const dyn = [];
    const rootEl = this.compile(memo.surface, dyn);
    if (memo.mode === 'fallback') {
      this.mountEl.dataset.heal = 'fallback';
      const table = rootEl.querySelector ? rootEl.querySelector('sf-data-table') : null;
      if (table) table.setAttribute('data-fallback', 'true');
    } else {
      this.mountEl.dataset.heal = memo.mode;
    }
    this.mountEl.replaceChildren(rootEl);
    this._mountedKey = key;
    // Render epoch: incremented on every confirmed clean (re)mount. The harness
    // waits on this to confirm a spec-op re-mounted cleanly (protocol §6).
    if (typeof window !== 'undefined') {
      window.__SF_RENDER_EPOCH__ = (window.__SF_RENDER_EPOCH__ || 0) + 1;
    }

    this.publish([...memo.diagnostics, ...dyn]);
  }

  pickSurface(spec, viewport) {
    const s = (spec && spec.surfaces) || {};
    // C12: one model, separately-designed surfaces. Mobile falls back to desktop
    // if a spec only authored one layout.
    if (viewport === 'mobile') return s.mobile || s.desktop;
    return s.desktop;
  }

  refreshBindings() {
    for (const { el, path } of this._bindEls) {
      const val = this.store.resolve(path);
      if (val !== undefined) el.value = val;
    }
    for (const el of this._navEls) this._applyNav(el);
  }

  publish(diagnostics) {
    if (typeof window === 'undefined') return;
    window.__SF_DIAGNOSTICS__ = [...diagnostics, ...consoleErrors];
    // Publish the latest authoritative session state (incl. shared nav/cursor) so
    // cross-actor journeys can read propagated nav state directly (protocol §6).
    window.__SF_STATE__ = this.store.state;
    window.__SF_RUNTIME__ = {
      renderCount: this.renderCount,
      memoSize: this._memo.size,
      viewport: this.viewport(),
      healMode: this.lastMode,
      runtimeVersion: RUNTIME_VERSION,
      ok: diagnostics.length === 0 && consoleErrors.length === 0,
    };
  }
}

// ---- boot ------------------------------------------------------------------
export async function boot() {
  installErrorCapture();
  if (typeof window !== 'undefined') window.__SF_DIAGNOSTICS__ = window.__SF_DIAGNOSTICS__ || [];

  const params = new URLSearchParams(location.search);
  const session = params.get('session') || 's1';
  const actor = params.get('actor') || 'A';
  const role = params.get('role') || 'editor';
  const wsUrl = params.get('ws') || null;
  // ?seed = the version-of-record fixture that seeds this session's active spec on the
  // server (isomorphic "live"/"preview"/"checkpoint" are ONE session model, differing
  // only by seed, protocol §8). ?token = the per-session secret that keeps a
  // privileged role from being downgraded to `watch` (protocol §8.3). Both optional.
  const seedRef = params.get('seed') || null;
  const token = params.get('token') || null;

  let schema = null;
  try {
    schema = await fetch('/fabric/schema.json').then((r) => r.json());
  } catch (e) {
    console.error('failed to load schema.json', e);
  }

  const store = new Store({ session, actor, role, wsUrl, seedRef, token });
  if (typeof window !== 'undefined') window.__SF_STORE__ = store;

  const mount = document.getElementById('app');
  const runtime = new Runtime({ store, schema, mount });
  if (typeof window !== 'undefined') window.__SF_RUNTIME_INSTANCE__ = runtime;

  runtime.start();
  await store.connect();
  return runtime;
}

if (typeof window !== 'undefined' && !window.__SF_NO_AUTOBOOT__) {
  boot().catch((e) => console.error('boot failed', e));
}
