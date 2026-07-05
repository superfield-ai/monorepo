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
// The diagnostic-kind helpers below are real, pure, and consumed by gates.ts.
// `gradeObservation` is fully implemented: it grades a client's re-derived semantic
// observation against an expected-observation half across the five frozen §10
// assertion classes (a)-(e), each compared SEMANTICALLY — strict equality for the
// verdict (a), SET equality for the diagnostic kinds (b), key-order-insensitive
// structural equality for accessibility (c) and cross-actor propagation (e), and an
// order-insensitive multiset for capability intents (d). The input/output shape and
// the assertion-class registry (`ASSERTION_CLASSES`) are frozen here so the runner
// and the recorded expected-observation halves grade against one stable contract.
// Grading NEVER produces a false green: a class the vector asserts but the
// observation omits FAILS, a `null`/empty observation fails every asserted class,
// and `GradeResult.implemented` is `true`.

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
  /** true=pass, false=fail */
  pass: boolean;
  detail: string;
}

export interface GradeResult {
  /** true iff every asserted class passed — NEVER a false green (a null class = fail). */
  pass: boolean;
  /** true now that issue #23 fills the per-class §10 grading (was false while stubbed). */
  implemented: boolean;
  classes: ClassGrade[];
}

// -----------------------------------------------------------------------------
// Pure comparison helpers for the (a)-(e) grading. Kept structural and
// order-insensitive where the protocol treats a field as a SET, so two conformant
// clients that emit the same facts in a different order still grade identically
// (docs/protocol.md §10.1 "semantic re-derivation").
// -----------------------------------------------------------------------------

/** Set equality over string arrays — the §10 (b) diagnostic-kind set semantics. */
function sameStringSet(a: unknown, b: unknown): boolean {
  const A = new Set(Array.isArray(a) ? (a as unknown[]).map(String) : []);
  const B = new Set(Array.isArray(b) ? (b as unknown[]).map(String) : []);
  if (A.size !== B.size) return false;
  for (const x of A) if (!B.has(x)) return false;
  return true;
}

/** Deterministic canonical JSON: object keys sorted recursively, arrays left in order. */
function canonicalJson(value: unknown): string {
  const norm = (v: any): any => {
    if (v === null || typeof v !== 'object') return v;
    if (Array.isArray(v)) return v.map(norm);
    const out: Record<string, any> = {};
    for (const k of Object.keys(v).sort()) out[k] = norm(v[k]);
    return out;
  };
  return JSON.stringify(norm(value));
}

/** Structural equality, insensitive to object key order (arrays stay order-sensitive). */
function deepEqualUnordered(a: unknown, b: unknown): boolean {
  return canonicalJson(a) === canonicalJson(b);
}

/**
 * Multiset equality over an array of objects, insensitive to element order — the
 * §10 (d) capability-intent semantics (a client may emit the same intents in any
 * order). Each element is canonicalised, then the canonical forms are sorted and
 * compared, so ordering never affects the verdict but duplicates still matter.
 */
function sameObjectMultiset(a: unknown, b: unknown): boolean {
  const A = (Array.isArray(a) ? a : []).map(canonicalJson).sort();
  const B = (Array.isArray(b) ? b : []).map(canonicalJson).sort();
  if (A.length !== B.length) return false;
  return A.every((x, i) => x === B[i]);
}

/** Grade one assertion class given the derived + expected field values. Pure. */
function gradeClass(c: AssertionClass, derivedVal: unknown, expectedVal: unknown): ClassGrade {
  // A vector that does not assert a class (expected field absent) is not graded
  // against it — the runner's other vectors still pin the class. This lets a
  // profile-limited client (e.g. a headless consumer with no a11y surface) be graded
  // only on the classes the vector actually records, without a false green.
  if (expectedVal === undefined) {
    return { id: c.id, field: c.field, pass: true, detail: `(${c.id}) ${c.label}: not asserted by this vector` };
  }
  let pass: boolean;
  switch (c.id) {
    case 'a': // accept/reject verdict — strict equality (§3, §5).
      pass = derivedVal === expectedVal;
      break;
    case 'b': // diagnostic KINDS — order-insensitive SET equality (§10.1).
      pass = sameStringSet(derivedVal, expectedVal);
      break;
    case 'd': // capability intents — order-insensitive multiset of tokens/targets (§7).
      pass = sameObjectMultiset(derivedVal, expectedVal);
      break;
    case 'c': // a11y roles/labels + operability (§3.4) — structural, key-insensitive.
    case 'e': // cross-actor propagation evidence (C8) — structural, key-insensitive.
    default:
      pass = deepEqualUnordered(derivedVal, expectedVal);
      break;
  }
  const detail = pass
    ? `(${c.id}) ${c.label}: match`
    : `(${c.id}) ${c.label}: expected ${canonicalJson(expectedVal)} but observed ${canonicalJson(derivedVal)}`;
  return { id: c.id, field: c.field, pass, detail };
}

/**
 * gradeObservation(derived, expected) -> GradeResult
 *
 * Grade a client's re-derived semantic observation against an expected-observation
 * half across the §10 (a)-(e) assertion classes. The SINGLE grading implementation
 * shared by the harness path and the standalone conformance runner (issue #23).
 *
 * Grading is SEMANTIC and never literal (§10 / C12): it compares verdicts, the
 * diagnostic-kind SET, a11y role/operability facts, capability-intent tokens, and
 * cross-actor propagation evidence — never DOM markup or pixels. Each class is
 * order-insensitive exactly where the protocol treats the field as a set, so two
 * conformant clients with different DOM but the same facts grade identically.
 *
 * A `null`/absent observation still grades (every asserted class fails), so a client
 * that reports nothing can never be mistaken for a pass. `implemented` is now `true`.
 */
export function gradeObservation(
  derived: SemanticObservation | null | undefined,
  expected: ExpectedObservation | null | undefined,
): GradeResult {
  const d: SemanticObservation = derived ?? {};
  const e: ExpectedObservation = expected ?? {};
  const classes: ClassGrade[] = ASSERTION_CLASSES.map((c) =>
    gradeClass(c, (d as any)[c.field], (e as any)[c.field]),
  );
  return { pass: classes.every((g) => g.pass === true), implemented: true, classes };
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
