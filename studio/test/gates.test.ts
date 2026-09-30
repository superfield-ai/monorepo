// test/gates.test.ts — executed gate-level coverage for validator diagnostic
// consumption (issue #21, protocol §10 / §5, C3/C4/C7).
//
// Canonical docs: docs/prd.md, docs/protocol.md §5 (validator diagnostic-kind
// vocabulary), docs/protocol.md §10 (the scoring stack: schema-valid · 0 unresolved
// bindings · 0 unknown components/actions · 0 console errors).
//
// WHY THIS FILE EXISTS: chord-runtime-js/compat.js/validator.js already emit the §5
// diagnostics (version-skew is asserted offline by test/validator.test.ts), and
// test/grading-seam.test.ts pins the shared diagnostic-kind helpers with INJECTED
// deps. What had ZERO executed CI coverage was vamp/gates.ts runGates consuming
// REAL validator diagnostics end-to-end: no test ran runGates over the actual
// chord-runtime-js/validator.js + chord-runtime-js/schema.json + chord-runtime-js/registry.js. A regression in
// gate-level diagnostic consumption (e.g. dropping the version-skew kind from the
// schema gate detail, or mis-routing missing-binding) would have been invisible.
//
// This spec closes that gap: it executes runGates with the REAL, lazily-loaded
// dependencies (no dependency injection) and asserts each contracted diagnostic
// kind reaches the correct gate. Fully offline and deterministic — the validator
// is pure isomorphic node code with no browser, server, network, or LLM. Inline
// fixtures only; no on-disk vectors. The suite runs under SF_LLM_PROVIDER=off
// (vitest.config.js) with passWithNoTests:false, so a green run is real evidence
// these assertions executed (>0 tests) — not a silent skip.

import { describe, it, expect } from 'vitest';

import { runGates } from '../vamp/gates';

// A minimal, self-contained spec that passes every static gate: a single entity,
// a whitelisted `markdown-editor` component, and a binding whose root ("Doc") is a
// real entity. Mutated clones below trip exactly one diagnostic class each.
const VALID_SPEC = Object.freeze({
  name: 'gate-fixture',
  runtimeVersion: '1',
  entities: [{ name: 'Doc', fields: [{ name: 'body', type: 'markdown' }] }],
  surfaces: {
    desktop: {
      component: 'markdown-editor',
      bind: 'Doc.body',
      props: { label: 'Editor' },
    },
  },
});

// The domain spec is untrusted dynamic JSON (protocol §3) — clone to a loose
// object so tests can mutate any field without fighting the frozen literal type.
const clone = (x: unknown): any => JSON.parse(JSON.stringify(x));
const gate = (res: any, id: string) => res.gates.find((g: any) => g.id === id);
const kindsOf = (detail: any): string[] =>
  Array.isArray(detail) ? detail.map((d: any) => d.kind) : [];

describe('runGates — executed consumption of REAL validator diagnostics (§5)', () => {
  it('passes every static gate on a valid inline spec (control case)', async () => {
    // No dependency injection: runGates lazily loads chord-runtime-js/validator.js +
    // schema.json + registry.js and grades against them for real.
    const res = await runGates({ id: 'valid', spec: clone(VALID_SPEC) });

    expect(res.pass).toBe(true);
    expect(gate(res, 'schema-valid').pass).toBe(true);
    expect(gate(res, 'bindings-resolved').pass).toBe(true);
    expect(gate(res, 'vocabulary-known').pass).toBe(true);
    expect(gate(res, 'console-clean').pass).toBe(true);
  });

  it('routes a runtimeVersion skew to the schema-valid gate as a version-skew diagnostic (C7)', async () => {
    // runtimeVersion:'2' is incompatible with the runtime major "1": chord-runtime-js/compat.js
    // checkCompat emits { kind:'version-skew', path:'runtimeVersion' } (pass 1 of
    // validateSpec). The schema enum ["1"] also flags it, so the detail carries both
    // — the AC only requires the version-skew entry to reach the gate.
    const spec = clone(VALID_SPEC);
    spec.runtimeVersion = '2';
    const res = await runGates({ id: 'skew', spec });

    const schemaGate = gate(res, 'schema-valid');
    expect(schemaGate.pass).toBe(false);
    expect(res.pass).toBe(false);

    expect(Array.isArray(schemaGate.detail)).toBe(true);
    const skew = schemaGate.detail.find((d: any) => d.kind === 'version-skew');
    expect(skew).toBeDefined();
    expect(skew.path).toBe('runtimeVersion');
  });

  it('routes an unresolvable binding to the bindings-resolved gate as missing-binding (C4)', async () => {
    // "Ghost" is neither an entity nor "session"; the binding path is structurally
    // schema-valid (matches bindPath) so the failure is a SEMANTIC missing-binding,
    // not a schema rejection. The schema gate's detail filters to schema/version-skew
    // kinds only, so it stays empty — proving the bindings gate is the one consuming
    // the diagnostic (the whole-validator `ok` still flips the schema-valid gate).
    const spec = clone(VALID_SPEC);
    spec.surfaces.desktop = {
      component: 'markdown-editor',
      bind: 'Ghost.body',
      props: { label: 'phantom' },
    };
    const res = await runGates({ id: 'missing', spec });

    // No structural schema / version-skew diagnostics: the failure is purely semantic.
    expect(kindsOf(gate(res, 'schema-valid').detail)).toEqual([]);
    const bindingsGate = gate(res, 'bindings-resolved');
    expect(bindingsGate.pass).toBe(false);
    expect(kindsOf(bindingsGate.detail)).toContain('missing-binding');
    expect(res.pass).toBe(false);
  });

  it('routes an unknown component to the vocabulary-known gate as unknown-component (C3)', async () => {
    const spec = clone(VALID_SPEC);
    spec.surfaces.desktop.component = 'spaceship'; // not a whitelisted primitive
    const res = await runGates({ id: 'unknown-component', spec });

    const vocabularyGate = gate(res, 'vocabulary-known');
    expect(vocabularyGate.pass).toBe(false);
    expect(kindsOf(vocabularyGate.detail)).toContain('unknown-component');
    expect(res.pass).toBe(false);
  });

  it('routes an unknown capability to the vocabulary-known gate as unknown-capability (C3)', async () => {
    // A capability that matches the schema pattern but is NOT whitelisted is
    // structurally valid, so the failure is a SEMANTIC unknown-capability — the
    // schema gate's (schema/version-skew) detail stays empty, isolating capability-
    // token consumption in the vocabulary gate from any structural rejection.
    const spec = clone(VALID_SPEC);
    spec.actions = [{ name: 'sneak', capability: 'studio.exfiltrate' }];
    const res = await runGates({ id: 'unknown-capability', spec });

    expect(kindsOf(gate(res, 'schema-valid').detail)).toEqual([]);
    const vocabularyGate = gate(res, 'vocabulary-known');
    expect(vocabularyGate.pass).toBe(false);
    expect(kindsOf(vocabularyGate.detail)).toContain('unknown-capability');
    expect(res.pass).toBe(false);
  });

  it('unions a RUNTIME-captured diagnostic into the bindings gate (static+runtime seam)', async () => {
    // Some failures are only observable at render time. runGates unions the static
    // validator diagnostics with the runtime capture (window.__SF_DIAGNOSTICS__) via
    // the shared grading seam, so a runtime-only missing-binding must still fail the
    // bindings gate even though the spec is statically valid.
    const res = await runGates({
      id: 'runtime-diag',
      spec: clone(VALID_SPEC),
      capture: {
        diagnostics: [{ kind: 'missing-binding', message: 'no rows at render', path: 'surfaces.desktop.bind' }],
        console: [],
      },
    });

    expect(gate(res, 'schema-valid').pass).toBe(true); // statically clean
    const bindingsGate = gate(res, 'bindings-resolved');
    expect(bindingsGate.pass).toBe(false); // runtime diagnostic still fails the gate
    expect(kindsOf(bindingsGate.detail)).toContain('missing-binding');
  });
});
