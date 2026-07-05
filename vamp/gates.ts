// vamp/gates.ts
// PART B — deterministic completeness gates over a CAPTURED VARIANT.
//
// protocol §10 scoring stack, step 1 (cheapest / most objective first):
//   schema valid (reuse chord-runtime-js/validator.js) · 0 unresolved bindings ·
//   0 unknown components/actions · 0 console errors.
// Fail => the variant is REJECTED before any judging (C8: a gate failure means the
// variant cannot be "complete" no matter how it looks).
//
// Pure over its inputs: takes { spec, capture } and the validator deps, returns
// { pass, gates:[{ id, pass, detail }] }. No driving, no I/O beyond the one-time
// dependency load (validator + schema + registry), which is cached.
//
// Self-verified constraints touching this file: C3 (unknown component/capability
// detected), C4 (missing-binding detected), C5 (untrusted spec is schema-validated
// here, the same validator the runtime uses), C8 (gate is a hard pass/fail).
//
// This gate is part of the in-process harness grading path. Its diagnostic-kind
// consumption (union of static + runtime diagnostics, filtered by §5 kind) is
// delegated to the SHARED grading seam (vamp/grading.ts, protocol §10), so this
// path, the gate-level coverage (issue #21), and the standalone conformance runner
// (issue #23) all agree on ONE diagnostic-kind implementation.

import { readFile } from 'node:fs/promises';
import { collectDiagnostics, filterByKind, type Diagnostic } from './grading';

// The domain spec is untrusted dynamic JSON — keep it loosely typed (protocol §3).
type Spec = Record<string, any>;
type Deps = { validateSpec: (spec: Spec, deps: any) => { ok: boolean; diagnostics: Diagnostic[] }; registry: any; schema: any };

let _depsPromise: Promise<Deps> | undefined;

/**
 * Load the deterministic-validation dependencies ONCE and cache them.
 * Reuses chord-runtime-js/validator.js (the SAME validator the runtime self-heals with —
 * protocol §5, isomorphic browser+node) and chord/schema.json + chord-runtime-js/registry.js.
 * The registry export shape is normalized defensively so this seam survives whether
 * the module exports `registry`, a default, or a namespace.
 */
export function loadDeps(): Promise<Deps> {
  if (!_depsPromise) {
    _depsPromise = (async () => {
      const [{ validateSpec }, registryMod, schemaText] = await Promise.all([
        import('../chord-runtime-js/validator.js'),
        import('../chord-runtime-js/registry.js'),
        readFile(new URL('../chord/schema.json', import.meta.url), 'utf8'),
      ]);
      const registry = (registryMod as any).registry ?? (registryMod as any).default ?? registryMod;
      const schema = JSON.parse(schemaText);
      return { validateSpec, registry, schema };
    })();
  }
  return _depsPromise;
}

function isErrorConsoleEntry(e: any): boolean {
  if (e == null) return false;
  if (typeof e === 'string') return /\berror\b/i.test(e);
  const level = String(e.type ?? e.level ?? e.kind ?? '').toLowerCase();
  return level === 'error' || level === 'pageerror' || level === 'crash';
}

function consoleErrors(capture: any): any[] {
  const log = Array.isArray(capture?.console) ? capture.console : [];
  return log.filter(isErrorConsoleEntry);
}

function runtimeDiagnostics(capture: any): Diagnostic[] {
  return Array.isArray(capture?.diagnostics) ? capture.diagnostics : [];
}

/**
 * runGates(variant, deps?) -> { pass, gates }
 *   variant : { id, spec, capture: { console[], diagnostics[], ... } }
 *   deps    : { validateSpec, schema, registry }  (optional; lazily loaded + cached)
 *
 * Diagnostics from BOTH the static validator (validateSpec) and the runtime capture
 * (window.__SF_DIAGNOSTICS__, surfaced by the harness capture()) are unioned, because
 * some failures (e.g. a binding path that has no real data) are only observable at
 * runtime, while others (unknown component, schema shape) are static.
 */
export async function runGates(variant: any, deps?: Deps) {
  deps = deps ?? (await loadDeps());
  const { validateSpec, registry, schema } = deps;
  const spec = variant?.spec;
  const capture = variant?.capture ?? {};

  // Gate 1 — schema valid (static, reuse the runtime's own validator). C5.
  let validation: { ok: boolean; diagnostics: Diagnostic[] };
  try {
    validation = validateSpec(spec, { schema, registry });
  } catch (err: any) {
    validation = {
      ok: false,
      diagnostics: [{ kind: 'schema', message: `validator threw: ${err?.message ?? err}`, path: '' }],
    };
  }
  const staticDiags = Array.isArray(validation?.diagnostics) ? validation.diagnostics : [];
  // Union static (validator) + runtime (capture) diagnostics via the shared seam.
  const allDiags = collectDiagnostics(staticDiags, runtimeDiagnostics(capture));

  const schemaGate = {
    id: 'schema-valid',
    pass: validation?.ok === true,
    detail: validation?.ok
      ? 'spec validates against chord-runtime-js/schema.json'
      : filterByKind(staticDiags, ['schema', 'version-skew']),
  };

  // Gate 2 — 0 unresolved bindings. C4.
  const missing = filterByKind(allDiags, ['missing-binding']);
  const bindingsGate = {
    id: 'bindings-resolved',
    pass: missing.length === 0,
    detail: missing.length ? missing : '0 unresolved bindings',
  };

  // Gate 3 — 0 unknown components / actions. C3.
  const unknown = filterByKind(allDiags, ['unknown-component', 'unknown-capability']);
  const vocabularyGate = {
    id: 'vocabulary-known',
    pass: unknown.length === 0,
    detail: unknown.length ? unknown : '0 unknown components/actions',
  };

  // Gate 4 — 0 console errors. (loaded-but-throwing != complete.)
  const errs = consoleErrors(capture);
  const consoleGate = {
    id: 'console-clean',
    pass: errs.length === 0,
    detail: errs.length ? errs : '0 console errors',
  };

  const gates = [schemaGate, bindingsGate, vocabularyGate, consoleGate];
  return { pass: gates.every((g) => g.pass), gates };
}

export default { runGates, loadDeps };
