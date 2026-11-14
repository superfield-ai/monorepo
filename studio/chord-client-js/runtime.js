// chord-client-js/runtime.js — the Alpine.js app shell (protocol §3/§3.4, C1-C13).
//
// Phase-4 of the Chord/Vamp refactor (chord/REFACTOR-PLAN.md): re-host fabric's Lit
// runtime on Alpine.js + HTML <template>s, PRESERVING every framework-neutral
// algorithm and every `window.__SF_*` global the Vamp harness asserts on. Only the
// Lit/DOM RENDERING mechanics are rewritten (see primitives.js); the pure/isomorphic
// core is REUSED VERBATIM via chord-runtime-js/ (dev-scout #70's framework-neutral
// shared home — see chord/REFACTOR-PLAN.md "shared-module home"; #74 relocated the
// real files here and retired the Lit client):
//
//   validator.js  — validateSpec + its 5 diagnostic kinds
//   registry.js   — the 19 component names, 5 capabilities, NAV_INTENTS('open')
//   compat.js     — RUNTIME_VERSION + the empty-version carve-out
//   store.js      — the whole Store (WS wire, resolve(), offline read-only, sendNav…)
//
// The re-hosted (framework-neutral) ALGORITHMS below — selfHeal/repair/fallbackSpec,
// the 3 capability impls, dispatch, memo(stableHash|viewport, limit 32), viewport,
// pickSurface, error capture, publish — are lifted essentially as-is from the
// retired Lit client's runtime module. Alpine is the reactive HOST: the render loop runs inside an
// Alpine effect over $store.sf.tick, replacing Lit reactivity + the manual microtask
// schedule; the primitives render in LIGHT DOM so the conformance probe sees the same
// accessible tree it saw for the Lit client.
import Alpine from 'alpinejs';
import { validateSpec } from '../chord-runtime-js/validator.js';
import * as registry from '../chord-runtime-js/registry.js';
import { RUNTIME_VERSION } from '../chord-runtime-js/compat.js';
import { Store } from '../chord-runtime-js/store.js';
import { createPrimitive, refillPrimitive, slotOf, SLOTTED } from './primitives.js';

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
  // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) REMOVE: decision pending: this handler calls
  // store.sendPromote, which no server implements; delete it with the capability or route it to the new wire op.
  'surface.promote': (payload, ctx) => {
    const id = payload && (payload.id ?? payload.variantId);
    ctx.store.sendPromote(id);
  },
};

const NAV_AWARE = new Set(['outline', 'markdown-preview', 'markdown-editor']);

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
    // Store 'change' -> bump the Alpine-reactive tick so the render effect re-runs.
    this.store.addEventListener('change', () => {
      const s = typeof window !== 'undefined' && window.Alpine ? window.Alpine.store('sf') : null;
      if (s) s.tick += 1;
      else this.schedule(); // headless / Alpine-absent fallback
    });
    // Track the working editor copy (fires from markdown-editor / field templates).
    this.mountEl.addEventListener('sf-input', (e) => {
      const doc = this.store.activeDocument();
      if (doc) this.working[doc.id] = e.detail.value;
    });
    // The render loop, driven by Alpine reactivity (the Lit-reactivity replacement).
    if (typeof window !== 'undefined' && window.Alpine) {
      window.Alpine.effect(() => {
        // eslint-disable-next-line no-unused-expressions
        window.Alpine.store('sf').tick; // reactive dependency
        this.render();
      });
    } else {
      this.schedule();
    }
  }

  // Microtask-coalesced fallback (used only when Alpine is unavailable, e.g. headless).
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
    return { effSpec: fb, diagnostics: [...v1.diagnostics, ...v3.diagnostics], mode: 'fallback' };
  }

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
    const bind = candidatePaths.find((p) => {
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
  // Rewritten from Lit createElement/el.props to template-cloned light DOM, but the
  // binding DECISIONS (bind resolve -> missing-binding placeholder; action wiring;
  // nav-aware collection; recursion) are preserved exactly.
  compile(node, dyn) {
    if (!node || typeof node !== 'object') return this.placeholder('invalid node', 'schema');
    const name = node.component;
    if (!registry.hasComponent(name)) {
      dyn.push({ kind: 'unknown-component', path: 'surface', message: `unknown component "${name}"` });
      return this.placeholder(`unknown component: ${name}`, 'unknown-component');
    }

    const ctx = {
      props: node.props || {},
      value: undefined,
      action: typeof node.action === 'string' ? node.action : undefined,
      onAction: (n, p) => this.dispatch(n, p),
      headings: [],
      activeHeading: null,
    };

    if (typeof node.bind === 'string') {
      const val = this.store.resolve(node.bind);
      if (val === undefined) {
        dyn.push({ kind: 'missing-binding', path: node.bind, message: `unresolved binding: ${node.bind}` });
        return this.placeholder(`missing binding: ${node.bind}`, 'missing-binding');
      }
      ctx.value = val;
    }

    if (NAV_AWARE.has(name)) this._applyNav(ctx);

    const el = createPrimitive(name, ctx);

    if (typeof node.bind === 'string') this._bindEls.push({ el, path: node.bind });
    if (NAV_AWARE.has(name)) this._navEls.push(el);

    if (Array.isArray(node.children)) {
      const slot = SLOTTED.has(name) ? slotOf(el) : el;
      for (const child of node.children) slot.appendChild(this.compile(child, dyn));
    }
    return el;
  }

  placeholder(message, kind) {
    return createPrimitive('placeholder', {
      props: { message, kind }, value: undefined, action: undefined,
      onAction: () => {}, headings: [], activeHeading: null,
    });
  }

  _applyNav(ctx) {
    const nav = this.store.state.nav || {};
    ctx.activeHeading = nav.headingId ?? null;
    const doc = this.store.activeDocument();
    ctx.headings = (doc && doc.headings) || [];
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
      if (this._mountedKey !== '__empty__') {
        this.mountEl.replaceChildren(this.placeholder('Loading application…', 'schema'));
        this._mountedKey = '__empty__';
      }
      this.publish([]);
      return;
    }

    const key = `${stableHash(spec)}|${viewport}`;

    // C10: identical intent => reuse the healed/compiled decision; only refresh
    // bound data in place so the UI does not reshuffle. (Does NOT bump the epoch.)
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
      const table = rootEl.querySelector
        ? rootEl.querySelector('[data-sf-component="data-table"]')
        : null;
      if (table) table.setAttribute('data-fallback', 'true');
    } else {
      this.mountEl.dataset.heal = memo.mode;
    }
    this.mountEl.replaceChildren(rootEl);
    this._mountedKey = key;
    // Render epoch: bumped ONLY on a confirmed clean full (re)mount. The harness
    // waits on this to confirm a spec-op re-mounted cleanly (protocol §6).
    if (typeof window !== 'undefined') {
      window.__SF_RENDER_EPOCH__ = (window.__SF_RENDER_EPOCH__ || 0) + 1;
    }

    this.publish([...memo.diagnostics, ...dyn]);
  }

  pickSurface(spec, viewport) {
    const s = (spec && spec.surfaces) || {};
    if (viewport === 'mobile') return s.mobile || s.desktop;
    return s.desktop;
  }

  refreshBindings() {
    for (const { el, path } of this._bindEls) {
      const val = this.store.resolve(path);
      if (val !== undefined) { el.__sfCtx.value = val; refillPrimitive(el); }
    }
    for (const el of this._navEls) {
      this._applyNav(el.__sfCtx);
      refillPrimitive(el);
    }
  }

  publish(diagnostics) {
    if (typeof window === 'undefined') return;
    window.__SF_DIAGNOSTICS__ = [...diagnostics, ...consoleErrors];
    window.__SF_STATE__ = this.store.state;
    const ok = diagnostics.length === 0 && consoleErrors.length === 0;
    window.__SF_RUNTIME__ = {
      renderCount: this.renderCount,
      memoSize: this._memo.size,
      viewport: this.viewport(),
      healMode: this.lastMode,
      runtimeVersion: RUNTIME_VERSION,
      ok,
    };
    // Mirror into the Alpine store so the bound status live-region updates.
    if (window.Alpine) {
      const s = window.Alpine.store('sf');
      if (s) {
        s.renderCount = this.renderCount;
        s.healMode = this.lastMode;
        s.ok = ok;
        s.diagnostics = window.__SF_DIAGNOSTICS__.length;
      }
    }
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
  const seedRef = params.get('seed') || null;
  // The token and the vouch secret ride the URL FRAGMENT (`#token=...&vouch=...`), which the browser never
  // sends to a server or a proxy log. A legacy `?token=` query is no longer read.
  const hashParams = new URLSearchParams((location.hash || '').replace(/^#/, ''));
  const token = hashParams.get('token') || null;
  const vouch = hashParams.get('vouch') || null;
  if (token || vouch) {
    try {
      history.replaceState(null, '', location.pathname + location.search);
    } catch {
      /* keep the fragment if the history API is unavailable */
    }
  }

  let schema = null;
  try {
    schema = await fetch('/chord/schema.json').then((r) => r.json());
  } catch (e) {
    console.error('failed to load schema.json', e);
  }

  const store = new Store({ session, actor, role, wsUrl, seedRef, token, vouch });
  if (typeof window !== 'undefined') window.__SF_STORE__ = store;

  const mount = document.getElementById('app');
  const runtime = new Runtime({ store, schema, mount });
  if (typeof window !== 'undefined') window.__SF_RUNTIME_INSTANCE__ = runtime;

  // Start Alpine as the reactive host (idempotent). The render loop is an Alpine
  // effect over $store.sf.tick registered in runtime.start().
  if (typeof window !== 'undefined' && !window.Alpine) {
    window.Alpine = Alpine;
    Alpine.store('sf', { tick: 0, renderCount: 0, healMode: 'valid', ok: true, diagnostics: 0 });
    Alpine.start();
  }

  runtime.start();
  await store.connect();
  return runtime;
}

if (typeof window !== 'undefined' && !window.__SF_NO_AUTOBOOT__) {
  boot().catch((e) => console.error('boot failed', e));
}
