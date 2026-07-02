// testkit/grading.ts — the shared semantic-assertion / grading seam (protocol §10).
//
// Canonical docs: docs/protocol.md §10 (conformance, assertion classes (a)-(e),
// the never-literal rule), §5 (validator diagnostic-kind vocabulary), §6 (the
// observation channel). This module is the ONE grading implementation shared by:
//
//   - the existing in-process harness grading path (testkit/gates.ts consumes the
//     diagnostic-kind helpers here — behaviour-preserving), and
//   - the standalone transport-level conformance runner (issue #23), which grades a
//     client's re-derived observation against an expected-observation half.
//
// It also pins the diagnostic-kind SET semantics that the gate-level coverage
// (issue #21) asserts, so a regression in diagnostic consumption is caught against
// this shared vocabulary rather than an ad-hoc report shape.
//
// SCOUT SEAM (issue #29): this is a stub-only integration pass. The diagnostic-kind
// helpers below are real, pure, and already consumed by gates.ts. `gradeObservation`
// is a FROZEN-SHAPE STUB: its per-class grading is intentionally not yet implemented
// (owned by issue #23, which fills each assertion class), but its input/output shape
// and the assertion-class registry are frozen here so #22 (which records the
// expected-observation halves) and #23 (which codes the runner) can proceed against
// a stable contract. The stub NEVER produces a false green: an ungraded class is
// reported `pass: null` and the overall result carries `implemented: false`.

// The domain spec / observation are untrusted dynamic JSON — typed loosely (§2).
export type Diagnostic = { kind: string; message?: string; path?: string };

// -----------------------------------------------------------------------------
// §5 diagnostic-kind vocabulary — the observable contract shared by the validator,
// the runtime capture, the gates, and the conformance runner. Frozen here so every
// consumer agrees on the exact set (issue #21 pins presence against this list).
// -----------------------------------------------------------------------------
export const DIAGNOSTIC_KINDS = Object.freeze([
  'schema',
  'unknown-component',
  'unknown-capability',
  'missing-binding',
  'version-skew',
] as const);

export type DiagnosticKind = (typeof DIAGNOSTIC_KINDS)[number];

/**
 * Union the static (validator) and runtime (capture) diagnostics into one array,
 * in that order. Some failures are only observable at runtime (a bind path with no
 * real data) while others are static (unknown component, schema shape); the gates
 * and the conformance runner both grade over the union. Pure.
 */
export function collectDiagnostics(
  staticDiags?: Diagnostic[] | null,
  runtimeDiags?: Diagnostic[] | null,
): Diagnostic[] {
  const s = Array.isArray(staticDiags) ? staticDiags : [];
  const r = Array.isArray(runtimeDiags) ? runtimeDiags : [];
  return [...s, ...r];
}

/** Diagnostics whose `kind` is one of `kinds`. Pure; preserves input order. */
export function filterByKind(diags: Diagnostic[] | null | undefined, kinds: readonly string[]): Diagnostic[] {
  const set = new Set(kinds);
  return (Array.isArray(diags) ? diags : []).filter((d) => set.has(d?.kind));
}

/**
 * The deduplicated SET of diagnostic kinds present in `diags` — the per-vector
 * diagnostic-kind set semantics of §10 (b). Order-insensitive; message text and
 * `path` are deliberately excluded (they are not part of the conformance contract).
 */
export function diagnosticKindSet(diags: Diagnostic[] | null | undefined): Set<string> {
  const out = new Set<string>();
  for (const d of Array.isArray(diags) ? diags : []) {
    if (d && typeof d.kind === 'string') out.add(d.kind);
  }
  return out;
}

/** True iff `diags` contains at least one diagnostic of `kind`. */
export function hasDiagnosticKind(diags: Diagnostic[] | null | undefined, kind: string): boolean {
  return diagnosticKindSet(diags).has(kind);
}

// -----------------------------------------------------------------------------
// The expected-observation assertion classes — the §10 (a)-(e) skeleton, frozen so
// the runner (#23), the recorded halves (#22), and the harness all name the same
// fields. Mirrors the field-level skeleton frozen in docs/protocol.md §10.1.
// -----------------------------------------------------------------------------
export interface AssertionClass {
  /** stable id "a".."e" (docs/protocol.md §10) */
  id: 'a' | 'b' | 'c' | 'd' | 'e';
  /** the field name carrying this class in an expected-observation half */
  field: 'verdict' | 'diagnosticKinds' | 'accessibility' | 'capabilityIntents' | 'propagation';
  /** short human label */
  label: string;
}

export const ASSERTION_CLASSES: readonly AssertionClass[] = Object.freeze([
  { id: 'a', field: 'verdict', label: 'accept/reject verdict' },
  { id: 'b', field: 'diagnosticKinds', label: 'diagnostic kinds' },
  { id: 'c', field: 'accessibility', label: 'a11y roles/labels + keyboard operability' },
  { id: 'd', field: 'capabilityIntents', label: 'capability-intent emission' },
  { id: 'e', field: 'propagation', label: 'cross-actor state propagation' },
] as const);

/** The semantic (never-literal) expected-observation half — the §10.1 skeleton. */
export interface ExpectedObservation {
  verdict?: 'accept' | 'reject';
  diagnosticKinds?: string[];
  accessibility?: Record<string, any>;
  capabilityIntents?: Array<Record<string, any>>;
  propagation?: Record<string, any>;
}

/** A client's re-derived semantic observation (§6), same field shape. */
export type SemanticObservation = ExpectedObservation;

export interface ClassGrade {
  id: AssertionClass['id'];
  field: AssertionClass['field'];
  /** true=pass, false=fail, null=not yet graded (stub) */
  pass: boolean | null;
  detail: string;
}

export interface GradeResult {
  /** false while any class is ungraded — NEVER a false green (issue #29 stub). */
  pass: boolean;
  /** false until issue #23 fills the per-class grading. */
  implemented: boolean;
  classes: ClassGrade[];
}

/**
 * gradeObservation(derived, expected) -> GradeResult
 *
 * Grade a client's re-derived semantic observation against an expected-observation
 * half across the §10 (a)-(e) assertion classes. The SINGLE grading implementation
 * shared by the harness path and the standalone conformance runner.
 *
 * SCOUT STUB (issue #29 / #23): the per-class comparisons are intentionally not yet
 * implemented — issue #23 replaces each `pass: null` branch with the real semantic
 * comparison (verdict equality, diagnostic-kind SET equality via diagnosticKindSet,
 * a11y role/operability facts, capability-intent tokens, propagation evidence),
 * reusing the pure helpers above. Until then this returns a loud, honest
 * `implemented: false` with every class ungraded, so no caller can mistake the stub
 * for a passing grade.
 */
export function gradeObservation(
  _derived: SemanticObservation | null | undefined,
  _expected: ExpectedObservation | null | undefined,
): GradeResult {
  const classes: ClassGrade[] = ASSERTION_CLASSES.map((c) => ({
    id: c.id,
    field: c.field,
    pass: null,
    detail: `(${c.id}) ${c.label}: grader not yet implemented (issue #23)`,
  }));
  return { pass: false, implemented: false, classes };
}

export default {
  DIAGNOSTIC_KINDS,
  ASSERTION_CLASSES,
  collectDiagnostics,
  filterByKind,
  diagnosticKindSet,
  hasDiagnosticKind,
  gradeObservation,
};
