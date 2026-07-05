// chord-runtime-js/validator.js — deterministic, isomorphic spec validator (protocol §5).
//
// Relocated here (issue #74, retiring the Lit client's directory) as the
// framework-neutral shared home for chord-client-js/runtime.js (browser ESM) and
// agent/consumer.ts (Node) — see chord/REFACTOR-PLAN.md D7. Byte-identical semantics
// to the module this replaces (formerly this same filename under the retired
// directory).
//
//   validateSpec(spec, { schema, registry }) -> { ok: boolean, diagnostics: [] }
//   Diagnostic = { kind, message, path }
//   kind ∈ "schema" | "unknown-component" | "unknown-capability"
//        | "missing-binding" | "version-skew"
//
// Used by BOTH the runtime (self-heal / fallback) and the eval gates, so it must
// be pure (no I/O), deterministic, and importable in the browser with NO build
// step.
//
// DESIGN NOTE on Ajv: JSON-Schema validation (protocol §5) invites a library like Ajv. Ajv 8 ships CommonJS in its
// `dist/` (no native ESM entry), so a static `import` of it inside a file that is
// also loaded as a raw browser ES module breaks the runtime module graph — which
// would blank-box the whole app and violate C3/C9 ("never a blank box"). To keep
// validator.js TRULY isomorphic and dependency-free, schema validation is done by
// a small, deterministic draft-2020-12 *subset* engine that implements exactly the
// keywords spec/schema.json uses (type, enum, pattern, required, properties,
// additionalProperties, items, minItems, minLength, anyOf, not, $ref, $defs,
// propertyNames). The seam (signature + diagnostic kinds) is unchanged, so this is
// an internal implementation choice invisible across the integration boundary.
// (The foundation phase validated the example specs with the same subset approach.)

import { checkCompat } from './compat.js';

// ---------------------------------------------------------------------------
// Subset JSON-Schema engine
// ---------------------------------------------------------------------------

function jsType(v) {
  if (v === null) return 'null';
  if (Array.isArray(v)) return 'array';
  return typeof v; // 'object' | 'string' | 'number' | 'boolean' | ...
}

function typeMatches(value, type) {
  const t = jsType(value);
  if (type === 'integer') return t === 'number' && Number.isInteger(value);
  if (type === 'number') return t === 'number';
  if (type === 'object') return t === 'object';
  return t === type;
}

function deepEqual(a, b) {
  if (a === b) return true;
  if (jsType(a) !== jsType(b)) return false;
  if (Array.isArray(a)) {
    if (a.length !== b.length) return false;
    return a.every((x, i) => deepEqual(x, b[i]));
  }
  if (a && typeof a === 'object') {
    const ka = Object.keys(a);
    const kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    return ka.every((k) => deepEqual(a[k], b[k]));
  }
  return false;
}

function resolveRef(ref, root) {
  // Only local JSON-pointer refs like "#/$defs/node" are used.
  if (typeof ref !== 'string' || !ref.startsWith('#/')) return undefined;
  const parts = ref
    .slice(2)
    .split('/')
    .map((p) => p.replace(/~1/g, '/').replace(/~0/g, '~'));
  let cur = root;
  for (const p of parts) {
    if (cur == null) return undefined;
    cur = cur[p];
  }
  return cur;
}

// Returns array of { path, message } schema errors (empty == valid).
function validateNode(value, schema, root, path, errors) {
  if (schema == null) return;
  if (schema === true) return;
  if (schema === false) {
    errors.push({ path, message: 'value is not allowed here' });
    return;
  }

  if (typeof schema.$ref === 'string') {
    const target = resolveRef(schema.$ref, root);
    if (target === undefined) {
      errors.push({ path, message: `unresolved $ref ${schema.$ref}` });
    } else {
      validateNode(value, target, root, path, errors);
    }
    return; // $refs in this schema are standalone (no meaningful siblings)
  }

  // type
  if (schema.type !== undefined) {
    const types = Array.isArray(schema.type) ? schema.type : [schema.type];
    if (!types.some((t) => typeMatches(value, t))) {
      errors.push({ path, message: `expected type ${types.join('|')}, got ${jsType(value)}` });
      return; // further keyword checks are unreliable on a type mismatch
    }
  }

  // enum
  if (Array.isArray(schema.enum)) {
    if (!schema.enum.some((opt) => deepEqual(value, opt))) {
      errors.push({ path, message: `value ${JSON.stringify(value)} not in enum` });
    }
  }

  // string facets
  if (typeof value === 'string') {
    if (typeof schema.minLength === 'number' && value.length < schema.minLength) {
      errors.push({ path, message: `string shorter than minLength ${schema.minLength}` });
    }
    if (typeof schema.pattern === 'string') {
      let re;
      try {
        re = new RegExp(schema.pattern);
      } catch {
        re = null;
      }
      if (re && !re.test(value)) {
        errors.push({ path, message: `string does not match pattern ${schema.pattern}` });
      }
    }
  }

  // array facets
  if (Array.isArray(value)) {
    if (typeof schema.minItems === 'number' && value.length < schema.minItems) {
      errors.push({ path, message: `array shorter than minItems ${schema.minItems}` });
    }
    if (schema.items) {
      value.forEach((item, i) => validateNode(item, schema.items, root, `${path}[${i}]`, errors));
    }
  }

  // object facets
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    const keys = Object.keys(value);
    if (Array.isArray(schema.required)) {
      for (const req of schema.required) {
        if (!Object.prototype.hasOwnProperty.call(value, req)) {
          errors.push({ path, message: `missing required property "${req}"` });
        }
      }
    }
    const props = schema.properties || {};
    if (schema.propertyNames) {
      for (const k of keys) {
        validateNode(k, schema.propertyNames, root, `${path}.<key:${k}>`, errors);
      }
    }
    for (const k of keys) {
      const childPath = path ? `${path}.${k}` : k;
      if (Object.prototype.hasOwnProperty.call(props, k)) {
        validateNode(value[k], props[k], root, childPath, errors);
      } else if (schema.additionalProperties === false) {
        errors.push({ path: childPath, message: `unexpected property "${k}"` });
      } else if (schema.additionalProperties && typeof schema.additionalProperties === 'object') {
        validateNode(value[k], schema.additionalProperties, root, childPath, errors);
      }
    }
  }

  // anyOf
  if (Array.isArray(schema.anyOf)) {
    const ok = schema.anyOf.some((sub) => {
      const sErr = [];
      validateNode(value, sub, root, path, sErr);
      return sErr.length === 0;
    });
    if (!ok) errors.push({ path, message: 'value does not match any allowed schema (anyOf)' });
  }

  // not
  if (schema.not !== undefined) {
    const nErr = [];
    validateNode(value, schema.not, root, path, nErr);
    if (nErr.length === 0) {
      errors.push({ path, message: 'value matches a forbidden schema (not)' });
    }
  }
}

function runSchema(spec, schema) {
  const errors = [];
  if (!schema || typeof schema !== 'object') {
    return [{ path: '', message: 'no schema provided to validator' }];
  }
  validateNode(spec, schema, schema, '', errors);
  return errors;
}

// ---------------------------------------------------------------------------
// Semantic passes (registry-aware): components, capabilities, bindings, actions
// ---------------------------------------------------------------------------

function regHas(registry, name) {
  if (!registry) return true; // no registry => cannot judge; defer to schema
  if (typeof registry.hasComponent === 'function') return registry.hasComponent(name);
  if (registry.COMPONENTS) return Object.prototype.hasOwnProperty.call(registry.COMPONENTS, name);
  return true;
}
function regHasCap(registry, cap) {
  if (!registry) return true;
  if (typeof registry.hasCapability === 'function') return registry.hasCapability(cap);
  if (registry.CAPABILITIES) return registry.CAPABILITIES.has(cap);
  return true;
}
function regIsNav(registry, name) {
  if (registry && typeof registry.isNavIntent === 'function') return registry.isNavIntent(name);
  return name === 'open';
}

function walkNode(node, ctx, path) {
  if (!node || typeof node !== 'object') return;
  const { registry, diagnostics, validActionRefs } = ctx;
  const name = node.component;

  if (typeof name === 'string' && !regHas(registry, name)) {
    diagnostics.push({
      kind: 'unknown-component',
      path: `${path}.component`,
      message: `unknown component "${name}"`,
    });
  }

  // Static binding check: the root token must be a known source (an entity name
  // or "session"). Dynamic "does the data actually exist" resolution happens at
  // render time in the runtime; this catches paths that can never resolve.
  if (typeof node.bind === 'string') {
    const root = node.bind.split('.')[0];
    if (!ctx.bindRoots.has(root)) {
      diagnostics.push({
        kind: 'missing-binding',
        path: `${path}.bind`,
        message: `binding "${node.bind}" has no source "${root}" (expected one of: ${[...ctx.bindRoots].join(', ')})`,
      });
    }
  }

  // node.action must resolve to a declared action or a reserved nav intent.
  if (typeof node.action === 'string' && !validActionRefs.has(node.action)) {
    diagnostics.push({
      kind: 'unknown-capability',
      path: `${path}.action`,
      message: `action reference "${node.action}" is not a declared action`,
    });
  }

  // collection primitives carry per-row navigation as props.rowAction.
  const rowAction = node.props && node.props.rowAction;
  if (typeof rowAction === 'string' && !validActionRefs.has(rowAction)) {
    diagnostics.push({
      kind: 'unknown-capability',
      path: `${path}.props.rowAction`,
      message: `rowAction "${rowAction}" is not a declared action`,
    });
  }

  if (Array.isArray(node.children)) {
    node.children.forEach((c, i) => walkNode(c, ctx, `${path}.children[${i}]`));
  }
}

function semanticPass(spec, registry, diagnostics) {
  if (!spec || typeof spec !== 'object') return;

  const entityNames = Array.isArray(spec.entities)
    ? spec.entities.map((e) => e && e.name).filter(Boolean)
    : [];
  const bindRoots = new Set([...entityNames, 'session']);

  const declaredActions = Array.isArray(spec.actions) ? spec.actions : [];
  const validActionRefs = new Set();
  for (const a of declaredActions) {
    if (a && typeof a.name === 'string') validActionRefs.add(a.name);
    // declared capability must be whitelisted
    if (a && typeof a.capability === 'string' && !regHasCap(registry, a.capability)) {
      diagnostics.push({
        kind: 'unknown-capability',
        path: `actions.${a.name}`,
        message: `action "${a.name}" uses unknown capability "${a.capability}"`,
      });
    }
  }
  // reserved pure-nav intents are always valid references
  for (const intent of ['open']) {
    if (regIsNav(registry, intent)) validActionRefs.add(intent);
  }

  // view.rowAction references
  if (spec.views && typeof spec.views === 'object') {
    for (const [vName, view] of Object.entries(spec.views)) {
      if (view && typeof view.rowAction === 'string' && !validActionRefs.has(view.rowAction)) {
        diagnostics.push({
          kind: 'unknown-capability',
          path: `views.${vName}.rowAction`,
          message: `view rowAction "${view.rowAction}" is not a declared action`,
        });
      }
    }
  }

  const ctx = { registry, diagnostics, validActionRefs, bindRoots };
  const surfaces = spec.surfaces || {};
  if (surfaces.desktop) walkNode(surfaces.desktop, ctx, 'surfaces.desktop');
  if (surfaces.mobile) walkNode(surfaces.mobile, ctx, 'surfaces.mobile');
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

export function validateSpec(spec, { schema, registry } = {}) {
  const diagnostics = [];

  // 1. compatibility manifest (version-skew, C7)
  for (const d of checkCompat(spec)) diagnostics.push(d);

  // 2. structural schema validation
  for (const e of runSchema(spec, schema)) {
    diagnostics.push({ kind: 'schema', path: e.path, message: e.message });
  }

  // 3. registry-aware semantics (components / capabilities / bindings / actions)
  semanticPass(spec, registry, diagnostics);

  return { ok: diagnostics.length === 0, diagnostics };
}

export default validateSpec;
