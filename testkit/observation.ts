// testkit/observation.ts — the pure (spec → semantic observation) projection.
//
// Canonical docs: docs/protocol.md §10 (conformance, assertion classes (a)-(e),
// the never-literal rule) and §10.1 (the frozen expected-observation field
// skeleton: verdict / diagnosticKinds / accessibility / capabilityIntents /
// propagation). This module RE-DERIVES the semantic observation half of a golden
// vector from a client's already-collected upstream outputs — the validator
// verdict, the runtime diagnostics, the in-page probe (testkit/journeys.ts
// inPageProbe), and the executed cross-actor journeys — and NEVER from raw markup
// or pixels. Two conformant clients with different DOM must derive the same
// observation for the same spec (§10.1 "semantic re-derivation").
//
// It is a PURE function over its inputs (no I/O, no driving): the test harness
// (examples/markdown-editor/tests/conformance-vectors.test.ts) drives the real
// reference client to produce those inputs, then calls deriveSemanticObservation
// and deep-diffs the result against the committed <name>.expected.json half. A
// reference-client regression therefore surfaces as a fixture diff, and an
// independent (non-JS) client has a concrete, documented target format to emit.
//
// The recorded VALUES for the three seed vectors live in the .expected.json halves
// alongside the fixtures; the FROZEN SHAPE + the diagnostic-kind SET semantics are
// owned by testkit/grading.ts and docs/protocol.md §10.1 (scout seam, issue #29).

import {
  collectDiagnostics,
  diagnosticKindSet,
  type Diagnostic,
  type SemanticObservation,
} from './grading';

// Re-export the frozen §10.1 observation type so consumers import the shape and the
// projection from one module.
export type { SemanticObservation, ExpectedObservation } from './grading';

// -----------------------------------------------------------------------------
// Inputs — the client's already-collected upstream outputs for ONE spec.
// -----------------------------------------------------------------------------

/** One executed cross-actor journey result (testkit/journeys.ts). */
export interface JourneyResult {
  id: string;
  pass: boolean;
  selectedHeadingId?: string | null;
  /** The accessible name of the entry B operated (bOperates), when applicable. */
  selectedText?: string | null;
  evidence?: Record<string, any>;
}

/** Everything deriveSemanticObservation needs — all client-observed or spec-declared. */
export interface DerivationInput {
  /** The domain spec that was fed downstream (§3). Untrusted dynamic JSON (§2). */
  spec: Record<string, any>;
  /** The static validator verdict (fabric/validator.js) — the source of class (a). */
  validation: { ok: boolean; diagnostics: Diagnostic[] };
  /** The in-page probe (testkit/journeys.ts inPageProbe) read from the client. */
  probe: any;
  /** Runtime diagnostics surfaced by the client (capture.diagnostics, §6). */
  runtimeDiagnostics?: Diagnostic[] | null;
  /** The executed cross-actor journeys, when this vector exercises propagation (e). */
  journeys?: JourneyResult[] | null;
}

// -----------------------------------------------------------------------------
// (c) accessibility — semantic roles/labels + operability, never tag names / markup.
// -----------------------------------------------------------------------------

// The in-page probe collapses `getAttribute('role') || tagName` into one string,
// so a primitive that carries no explicit ARIA role leaks its custom-element tag
// (e.g. "sf-outline"). The never-literal rule (§10.1) forbids tag names in the
// accessibility field, so we normalise: keep the value ONLY when it is a real ARIA
// role token; otherwise record `null` (the honest fact "no explicit ARIA role").
const ARIA_ROLES = new Set<string>([
  'button', 'link', 'tree', 'treeitem', 'navigation', 'list', 'listitem',
  'menu', 'menuitem', 'menuitemradio', 'option', 'listbox', 'combobox',
  'table', 'row', 'cell', 'gridcell', 'grid', 'columnheader', 'rowheader',
  'region', 'heading', 'group', 'tab', 'tablist', 'tabpanel', 'dialog',
  'toolbar', 'checkbox', 'radio', 'switch', 'textbox', 'searchbox',
]);

function normalizeRole(role: unknown): string | null {
  return typeof role === 'string' && ARIA_ROLES.has(role) ? role : null;
}

/** The single most common ARIA role across the outline entries, or null. */
function entryRoleOf(entries: any[]): string | null {
  const roles = entries.map((e) => normalizeRole(e?.role)).filter((r): r is string => !!r);
  if (!roles.length) return null;
  const counts = new Map<string, number>();
  for (const r of roles) counts.set(r, (counts.get(r) ?? 0) + 1);
  return [...counts.entries()].sort((a, b) => b[1] - a[1])[0][0];
}

function deriveAccessibility(probe: any): Record<string, any> {
  const o = probe?.outline ?? {};
  const entries: any[] = Array.isArray(o.entries) ? o.entries : [];
  const outline = o.present
    ? {
        present: true,
        role: normalizeRole(o.role),
        accessibleName: typeof o.label === 'string' && o.label.length ? o.label : null,
        entryCount: entries.length,
        entryRole: entryRoleOf(entries),
        // operability (§3.4): every entry must be keyboard-focusable to be operable.
        entriesOperable: entries.length > 0 && entries.every((e) => e?.focusable === true),
      }
    : { present: false };

  const f = probe?.fallback ?? {};
  const fallback = {
    present: f.present === true,
    kind: typeof f.kind === 'string' ? f.kind : null,
  };
  return { outline, fallback };
}

// -----------------------------------------------------------------------------
// (d) capabilityIntents — the raw dotted capability tokens a surface node invokes,
// matched against the spec's declared actions (§7). Spec-derived and deterministic;
// no handler code, no effects (never-literal, §10.1).
// -----------------------------------------------------------------------------

// Reserved pure-nav intents (validator regIsNav) resolve to no capability token.
const RESERVED_NAV_INTENTS = new Set<string>(['open']);

function collectActionRefs(node: any, out: Set<string>): void {
  if (!node || typeof node !== 'object') return;
  if (typeof node.action === 'string') out.add(node.action);
  const rowAction = node.props && node.props.rowAction;
  if (typeof rowAction === 'string') out.add(rowAction);
  if (Array.isArray(node.children)) for (const c of node.children) collectActionRefs(c, out);
}

function deriveCapabilityIntents(spec: Record<string, any>): Array<Record<string, any>> {
  const declared = new Map<string, { capability?: string; entity?: string }>();
  for (const a of Array.isArray(spec?.actions) ? spec.actions : []) {
    if (a && typeof a.name === 'string') declared.set(a.name, { capability: a.capability, entity: a.entity });
  }

  // Which declared actions does a SURFACE node actually reference (invoke)?
  const refs = new Set<string>();
  const surfaces = spec?.surfaces ?? {};
  for (const key of ['desktop', 'mobile']) collectActionRefs(surfaces[key], refs);

  const intents: Array<Record<string, any>> = [];
  const seen = new Set<string>();
  for (const ref of refs) {
    if (RESERVED_NAV_INTENTS.has(ref)) continue; // reserved nav intent → no capability token
    const decl = declared.get(ref);
    if (!decl || typeof decl.capability !== 'string') continue; // undeclared/unknown ref
    const target = typeof decl.entity === 'string' ? decl.entity : null;
    const dedupe = `${decl.capability}::${target ?? ''}`;
    if (seen.has(dedupe)) continue;
    seen.add(dedupe);
    intents.push({ token: decl.capability, target });
  }
  // Canonical order (token, then target) so the deep-diff is order-stable.
  intents.sort((a, b) => (a.token as string).localeCompare(b.token as string) || String(a.target).localeCompare(String(b.target)));
  return intents;
}

// -----------------------------------------------------------------------------
// (e) propagation — the C8 executed-assertion evidence shape: which authoritative
// state change a second actor observes after the first actor's op. Derived from the
// executed cross-actor journeys; no DOM diffs, no screenshots (never-literal).
// -----------------------------------------------------------------------------

function derivePropagation(journeys?: JourneyResult[] | null): Record<string, any> {
  const list = Array.isArray(journeys) ? journeys : [];
  const by = (id: string) => list.find((j) => j.id === id);
  const propagated = by('propagated');
  const bOperates = by('b-operates');
  const back = by('propagates-back');

  // No cross-actor journeys were executed for this vector (single-actor accept /
  // reject): the vector asserts no cross-actor propagation.
  if (!propagated && !bOperates && !back) return { crossActor: false };

  const ev = bOperates?.evidence ?? {};
  const observedValue =
    (bOperates && (bOperates.selectedHeadingId ?? ev.expectedValue ?? ev.expectedHeadingId)) ?? null;
  // (§2.5) the normative driving script that makes class (e) reproducible from the
  // VECTOR ALONE: which outline entry B operates (targetEntryIndex/targetEntryText),
  // the authoritative value that entry's op must yield (expectedValue, MUST equal
  // observedValue), and the exact ordered op sequence every ConformanceClient drives.
  // Every field is derived from the same journey inputs the projection already
  // receives (bOperates was driven by the vector's journey) — never invented — so an
  // independent Rust / second-TS client reproduces the step without the reference
  // adapter's hardcoded defaults. `ops` is the frozen op order from §2.5.
  const journey = {
    targetEntryIndex: typeof ev.targetEntryIndex === 'number' ? ev.targetEntryIndex : null,
    targetEntryText: (bOperates?.selectedText ?? ev.targetText) ?? null,
    expectedValue: observedValue,
    ops: ['A:spec-op', 'server:broadcast', 'B:nav@targetEntryIndex', 'server:broadcast', 'A:observe'],
  };
  return {
    crossActor: true,
    // the authoritative session-state field a second actor must observe change.
    stateChange: 'nav.headingId',
    surfacePropagated: propagated?.pass === true,
    operatedBySecondActor: bOperates?.pass === true,
    roundTrip: back?.pass === true,
    observedValue,
    journey,
  };
}

// -----------------------------------------------------------------------------
// The projection.
// -----------------------------------------------------------------------------

/**
 * deriveSemanticObservation(input) -> SemanticObservation
 *
 * Project a client's upstream outputs for ONE spec into the semantic
 * expected-observation half (§10.1 (a)-(e)). Pure and deterministic: the same
 * inputs always yield the same observation, and no field carries a DOM literal or
 * pixel value (enforced structurally by findDomLiteral / the conformance test).
 */
export function deriveSemanticObservation(input: DerivationInput): SemanticObservation {
  const { spec, validation, probe } = input;
  const allDiags = collectDiagnostics(validation?.diagnostics ?? [], input.runtimeDiagnostics ?? []);
  return {
    // (a) accept/reject verdict, identical to the schema/validator verdict (§3, §5).
    verdict: validation?.ok ? 'accept' : 'reject',
    // (b) diagnostic KINDS as a canonicalised set (sorted, deduplicated; kind
    //     membership only — never message/path). §10.1 set semantics.
    diagnosticKinds: [...diagnosticKindSet(allDiags)].sort(),
    // (c) a11y roles/labels + keyboard operability (§3.4), never tag names/markup.
    accessibility: deriveAccessibility(probe),
    // (d) capability tokens a surface node invokes, matched to declared actions (§7).
    capabilityIntents: deriveCapabilityIntents(spec),
    // (e) cross-actor state-propagation evidence (C8), from the executed journeys.
    propagation: derivePropagation(input.journeys),
  };
}

// -----------------------------------------------------------------------------
// The never-literal structural guard (§10 / C12) — reused by the conformance test
// over BOTH the recorded .expected.json halves and the freshly derived observations.
// -----------------------------------------------------------------------------

// Patterns that betray a DOM-literal / pixel value leaking into a semantic field:
//   - HTML markup or a custom-element tag ("<div>", "<sf-outline>")
//   - the outerHTML / innerHTML property name
//   - a CSS/attribute selector ("[data-...]", ".class", "#id", "sf-outline" tag)
//   - an inline image / screenshot data URL
const LITERAL_PATTERNS: Array<{ re: RegExp; why: string }> = [
  { re: /<[a-z!/]/i, why: 'HTML markup / tag' },
  { re: /outerhtml|innerhtml/i, why: 'DOM serialization property' },
  { re: /\[data-[a-z-]+/i, why: 'attribute selector' },
  { re: /data:image\//i, why: 'inline image / screenshot data URL' },
  { re: /screenshot|pixelbuffer|\bpng\b|\bjpe?g\b/i, why: 'pixel / screenshot reference' },
  { re: /^sf-[a-z-]+$/i, why: 'custom-element tag name' },
];

/**
 * Recursively scan a value for any DOM-literal or pixel artifact. Returns a
 * `{ path, value, why }` on the first offender, or null if the value is purely
 * semantic. Binary buffers (screenshots) are always offenders. Pure.
 */
export function findDomLiteral(value: unknown, path = '$'): { path: string; value: string; why: string } | null {
  if (value == null) return null;
  // Buffers / typed arrays are pixel/binary payloads by definition.
  if (typeof Buffer !== 'undefined' && Buffer.isBuffer?.(value)) {
    return { path, value: '<Buffer>', why: 'binary/pixel buffer' };
  }
  if (value instanceof Uint8Array || value instanceof ArrayBuffer) {
    return { path, value: '<bytes>', why: 'binary/pixel buffer' };
  }
  if (typeof value === 'string') {
    for (const { re, why } of LITERAL_PATTERNS) {
      if (re.test(value)) return { path, value, why };
    }
    return null;
  }
  if (Array.isArray(value)) {
    for (let i = 0; i < value.length; i++) {
      const hit = findDomLiteral(value[i], `${path}[${i}]`);
      if (hit) return hit;
    }
    return null;
  }
  if (typeof value === 'object') {
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      // a field literally named for markup/pixels is itself a violation.
      if (/^(dom|outerhtml|innerhtml|screenshot|axtree|pixels|html)$/i.test(k)) {
        return { path: `${path}.${k}`, value: `<${k}>`, why: 'DOM/pixel-named field' };
      }
      const hit = findDomLiteral(v, `${path}.${k}`);
      if (hit) return hit;
    }
    return null;
  }
  return null; // number / boolean — inert
}

export default { deriveSemanticObservation, findDomLiteral };
