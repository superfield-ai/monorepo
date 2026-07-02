// test/grading-seam.test.ts — offline coverage for the scout grading seam (issue #29).
//
// Canonical docs: docs/protocol.md §10 (conformance assertion classes (a)-(e), the
// never-literal rule, per-vector diagnostic-kind SET semantics) and §5 (diagnostic
// kinds). This is a stub-only integration pass: it asserts the SHAPE and the pure
// diagnostic-kind helpers of the shared grading seam (testkit/grading.ts), and that
// the existing harness grading path (testkit/gates.ts) consumes those helpers
// behaviour-preservingly. It does NOT assert real semantic grading — that is filled
// by issue #23. Fully offline and deterministic (no browser, no server, no LLM).

import { readFile } from 'node:fs/promises';
import { describe, it, expect } from 'vitest';

import {
  DIAGNOSTIC_KINDS,
  ASSERTION_CLASSES,
  collectDiagnostics,
  filterByKind,
  diagnosticKindSet,
  hasDiagnosticKind,
  gradeObservation,
  type Diagnostic,
} from '../testkit/grading';
import { runGates } from '../testkit/gates';

describe('grading seam — shared diagnostic-kind vocabulary (§5)', () => {
  it('freezes exactly the five §5 diagnostic kinds', () => {
    expect([...DIAGNOSTIC_KINDS].sort()).toEqual(
      ['missing-binding', 'schema', 'unknown-capability', 'unknown-component', 'version-skew'].sort(),
    );
  });
});

describe('grading seam — pure diagnostic helpers', () => {
  const staticDiags: Diagnostic[] = [
    { kind: 'schema', message: 's', path: 'x' },
    { kind: 'version-skew', message: 'v', path: 'runtimeVersion' },
  ];
  const runtimeDiags: Diagnostic[] = [{ kind: 'missing-binding', message: 'b', path: 'y' }];

  it('collectDiagnostics unions static then runtime, order-preserving', () => {
    expect(collectDiagnostics(staticDiags, runtimeDiags)).toEqual([...staticDiags, ...runtimeDiags]);
    expect(collectDiagnostics(null, undefined)).toEqual([]);
  });

  it('filterByKind selects only the requested kinds', () => {
    const all = collectDiagnostics(staticDiags, runtimeDiags);
    expect(filterByKind(all, ['missing-binding']).map((d) => d.kind)).toEqual(['missing-binding']);
    expect(filterByKind(all, ['schema', 'version-skew']).map((d) => d.kind)).toEqual([
      'schema',
      'version-skew',
    ]);
    expect(filterByKind(all, ['unknown-component'])).toEqual([]);
  });

  it('diagnosticKindSet is a deduplicated, message-insensitive SET (§10 (b))', () => {
    const set = diagnosticKindSet([
      { kind: 'schema', message: 'first' },
      { kind: 'schema', message: 'second' },
      { kind: 'version-skew' },
    ]);
    expect([...set].sort()).toEqual(['schema', 'version-skew']);
    expect(hasDiagnosticKind(staticDiags, 'version-skew')).toBe(true);
    expect(hasDiagnosticKind(staticDiags, 'missing-binding')).toBe(false);
  });
});

describe('grading seam — expected-observation skeleton (§10.1 (a)-(e))', () => {
  it('names exactly the five assertion classes a..e with their frozen fields', () => {
    expect(ASSERTION_CLASSES.map((c) => c.id)).toEqual(['a', 'b', 'c', 'd', 'e']);
    expect(ASSERTION_CLASSES.map((c) => c.field)).toEqual([
      'verdict',
      'diagnosticKinds',
      'accessibility',
      'capabilityIntents',
      'propagation',
    ]);
  });

  it('gradeObservation is implemented and grades every (a)-(e) class (issue #23)', () => {
    // matching observation: only the asserted (a) class is graded, and it passes.
    const res = gradeObservation({ verdict: 'accept' }, { verdict: 'accept' });
    expect(res.implemented).toBe(true);
    expect(res.pass).toBe(true);
    expect(res.classes.map((c) => c.id)).toEqual(['a', 'b', 'c', 'd', 'e']);
    for (const c of res.classes) expect(c.pass).toBe(true); // unasserted classes are not failed

    // a diverging verdict fails class (a) loudly — never a false green.
    const bad = gradeObservation({ verdict: 'reject' }, { verdict: 'accept' });
    expect(bad.pass).toBe(false);
    expect(bad.classes.find((c) => c.id === 'a')!.pass).toBe(false);
  });
});

describe('protocol §10.1 — the expected-observation skeleton is frozen in the doc', () => {
  it('docs/protocol.md carries the expected-observation format skeleton (reproducible, no manual review)', async () => {
    const md = await readFile(new URL('../docs/protocol.md', import.meta.url), 'utf8');
    // AC: grep -c 'expected-observation' docs/protocol.md >= 1
    expect(md).toContain('expected-observation');
    expect(md).toContain('expected-observation half');
    // the frozen field-level skeleton names every (a)-(e) field
    for (const field of ['verdict', 'diagnosticKinds', 'accessibility', 'capabilityIntents', 'propagation']) {
      expect(md).toContain(field);
    }
    // the frozen semantics are documented
    expect(md).toContain('never-literal rule');
    expect(md.toLowerCase()).toContain('per-vector diagnostic-kind set semantics');
  });
});

describe('grading seam — consumed by the existing harness gate path (behaviour-preserving)', () => {
  // Inject deps so this stays fully offline (no schema/validator load needed): the
  // point is that gates.ts routes its diagnostic-kind consumption through the shared
  // seam, unioning static + runtime diagnostics and filtering by §5 kind.
  const deps = {
    validateSpec: () => ({
      ok: false,
      diagnostics: [{ kind: 'version-skew', message: 'skew', path: 'runtimeVersion' }] as Diagnostic[],
    }),
    schema: {},
    registry: {},
  };

  it('routes version-skew to the schema gate and a runtime missing-binding to the bindings gate', async () => {
    const variant = {
      id: 'seam',
      spec: { runtimeVersion: '2' },
      capture: {
        diagnostics: [{ kind: 'missing-binding', message: 'no source', path: 'surfaces.desktop.bind' }],
        console: [],
      },
    };
    const res = await runGates(variant, deps as any);

    const schemaGate: any = res.gates.find((g: any) => g.id === 'schema-valid');
    expect(schemaGate.pass).toBe(false);
    expect(Array.isArray(schemaGate.detail)).toBe(true);
    expect(schemaGate.detail.map((d: any) => d.kind)).toContain('version-skew');

    const bindingsGate: any = res.gates.find((g: any) => g.id === 'bindings-resolved');
    expect(bindingsGate.pass).toBe(false);
    expect(bindingsGate.detail.map((d: any) => d.kind)).toContain('missing-binding');

    expect(res.pass).toBe(false);
  });
});
