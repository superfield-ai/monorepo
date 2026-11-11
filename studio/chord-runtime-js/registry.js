// chord-runtime-js/registry.js — the bounded vocabulary whitelist (protocol §3.4, C3).
//
// Relocated here (issue #74, retiring the Lit client's directory) as the
// framework-neutral shared home for chord-client-js/runtime.js (browser ESM) and
// agent/consumer.ts (Node) — see chord/REFACTOR-PLAN.md D7. Byte-identical semantics
// to the module this replaces (formerly this same filename under the retired
// directory).
//
// Maps each spec `component` name to its `<sf-...>` custom-element tag, and holds
// the capability whitelist for `action.capability`. This module is PURE DATA +
// pure predicates: no DOM, no imports, importable in browser AND node. The
// validator receives it as the `registry` argument; the runtime imports it to
// resolve tags. Keeping it import-free means the validator stays isomorphic.
//
// The component set is the exact 19-name protocol §3.4 vocabulary and matches the
// `componentName` enum in spec/schema.json one-for-one (so a spec that passes the
// schema can never reference a component the registry lacks).

export const COMPONENTS = Object.freeze({
  container: 'sf-container',
  stack: 'sf-stack',
  grid: 'sf-grid',
  text: 'sf-text',
  heading: 'sf-heading',
  badge: 'sf-badge',
  'key-value': 'sf-key-value',
  list: 'sf-list',
  'data-table': 'sf-data-table',
  form: 'sf-form',
  field: 'sf-field',
  'markdown-editor': 'sf-markdown-editor',
  'markdown-preview': 'sf-markdown-preview',
  outline: 'sf-outline',
  tree: 'sf-tree',
  timeline: 'sf-timeline',
  chart: 'sf-chart',
  action: 'sf-action',
  placeholder: 'sf-placeholder',
});

export const COMPONENT_NAMES = Object.freeze(Object.keys(COMPONENTS));

// SCOUT DECISION (issue #29 seam for issue #20) — chord-runtime-js/capabilities.json
// loading strategy (relocated from the retired directory's capabilities.json by
// issue #74). The
// machine-checkable capability registry (docs/protocol.md §7) is a declared normative
// addition: a pure-JSON chord-runtime-js/capabilities.json enumerating each token's
// effect + required authority. This module MUST stay import-free and isomorphic
// (browser + node, no DOM, no build step — see the header above and
// chord-runtime-js/validator.js's isomorphism note), so registry.js MUST NOT gain a
// JSON-module `import ... with { type: 'json' }` of that artifact (import assertions
// are not uniformly available in the raw-ESM browser path and would couple this file
// to a fetch/read).
//
// DECISION: keep the CAPABILITIES set below as a LITERAL here, and enforce exact
// agreement with chord-runtime-js/capabilities.json by a set-equality TEST (issue #20's
// test/capability-registry.test.ts), not by importing the JSON at runtime. The
// artifact is the normative source of record; this literal is the isomorphic mirror
// the validator consumes; the test makes drift between them RED. Issue #20 authors
// chord-runtime-js/capabilities.json and that sync test; it MUST NOT change this file's
// import-free contract or the five-token vocabulary below.
//
// Capability whitelist (C2/C3). action.capability MUST be one of these.
// entity.save     -> persist an entity (baseline save button)
// view.navigate   -> move the shared cursor/nav to a target (outline -> editor)
// surface.promote -> Operator Console: promote a variant's surface
// studio.steer    -> direct the running agent (chat/annotate/steer side-channel, §10)
// studio.publish  -> commit a steered preview as the version of record (§10, C15)
//
// The framework only validates that a spec's declared capability NAMES are known and
// enforces role->capability generically (server/session.ts isAllowed). It never acts
// on a capability's MEANING: studio.steer/studio.publish are interpreted entirely by
// the studio tooling (studio/server-ext.ts gates intents on them). Whitelisting the
// names here is what lets the baseline declare the studio capability matrix (C17;
// sanctioned by the Phase-3 plan "update chord-runtime-js/schema.json if the validator rejects it").
// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: decision pending: drop 'surface.promote' here if the
// capability is deleted (it must match chord/capabilities.json and the schema enum).
export const CAPABILITIES = Object.freeze(
  new Set(['entity.save', 'view.navigate', 'surface.promote', 'studio.steer', 'studio.publish'])
);

// Reserved pure-navigation intents: action-reference NAMES that resolve to a
// built-in view navigation and carry NO capability (kept as in the baseline
// spec skeleton, protocol §3.2 rowAction — baseline docList uses rowAction:"open"). These are always valid
// action references even though they are not declared in `actions[]`.
export const NAV_INTENTS = Object.freeze(new Set(['open']));

// Component the runtime renders for an unknown/failed node (C3/C9).
export const PLACEHOLDER_COMPONENT = 'placeholder';
// Polymorphic default used by the self-heal fallback (C9).
export const FALLBACK_COMPONENT = 'data-table';

export function hasComponent(name) {
  return typeof name === 'string' && Object.prototype.hasOwnProperty.call(COMPONENTS, name);
}

export function tagFor(name) {
  return COMPONENTS[name];
}

export function hasCapability(capability) {
  return CAPABILITIES.has(capability);
}

export function isNavIntent(name) {
  return NAV_INTENTS.has(name);
}
