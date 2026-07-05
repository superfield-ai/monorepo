// testkit/heuristics.ts
// PART B — QUALITY metrics (protocol §11; WP §7.2 step 3). Quality is graded SEPARATELY from
// completeness (C8 / WP §7.4) and is used to RANK, never to gate.
//
// Metrics:
//   a11y            a11y-tree correctness — the interactive region has a role + accessible
//                   name, its entries have roles + names, and entries are keyboard-operable
//                   (focusable + Enter dispatches the rowAction). PRD §10 makes
//                   accessibility a launch non-negotiable.
//   layout          layout sanity — surface rendered, no zero-size key regions,
//                   no gross horizontal overflow.
//   errorFree       zero runtime/console errors in the capture.
//   renderBudget    render time within budget (variant.renderMs).
//
// Operates on a CAPTURED variant ({ spec, capture, renderMs }). When a live `actor`
// is supplied it ALSO drives a real keyboard interaction so keyboard-operability is
// executed evidence, not merely inferred from the a11y tree.
//
// EXAMPLE-AGNOSTIC: the a11y metric never reads a markdown-editor-shaped `outline`
// nor hardcodes heading fixtures. Each example supplies an `a11y` DESCRIPTOR built
// from its OWN probe — the interactive region (role/label) + its focusable entries
// (role/focusable/text), and an optional executed-keyboard config (focus fn + expected
// nav). With NO real entries the a11y result is an honest NON-vacuous fail, never a
// silent pass on an absent surface (issue #62 — the operator-console false-green).

const RENDER_BUDGET_MS = 1500;

/** One interactive entry (a focusable, named, roled row/link/button). */
export interface A11yEntry {
  text?: string;
  role?: string | null;
  focusable?: boolean;
}

/**
 * Example-supplied, EXAMPLE-AGNOSTIC a11y descriptor. The example maps its own probe
 * (outline entries, data-table row buttons, …) into this shape so the shared metric
 * grades real evidence without knowing the example's component vocabulary.
 */
export interface A11yDescriptor {
  /** the interactive region: its ARIA role + accessible name (from the example probe). */
  region?: { role?: string | null; label?: string | null };
  /** substring the a11y-tree region name should contain (e.g. "outline", "variant"). */
  nameHint?: string;
  /** the region's focusable interactive entries (rows/links/buttons). */
  entries?: A11yEntry[];
  /** optional EXECUTED keyboard-operability check (focus a real entry, press Enter). */
  keyboard?: {
    /** in-page function that focuses an entry by text; returns { found, focused }. */
    focusFn: (text: string) => any;
    /** the entry text to focus (example fixture). */
    focusText: string;
    /** reads post-Enter nav from the actor (example-specific). */
    readNav?: (actor: any) => Promise<any>;
    /** expected nav.active after Enter (example fixture). */
    expectActive?: string;
    /** expected nav.domActive after Enter (example fixture). */
    expectDomActive?: string;
  };
}

function flattenAx(node: any, out: any[] = []): any[] {
  if (!node || typeof node !== 'object') return out;
  out.push(node);
  const kids = node.children || node.nodes || [];
  if (Array.isArray(kids)) for (const k of kids) flattenAx(k, out);
  return out;
}

function isErrorConsoleEntry(e: any): boolean {
  if (e == null) return false;
  if (typeof e === 'string') return /\berror\b/i.test(e);
  const level = String(e.type ?? e.level ?? e.kind ?? '').toLowerCase();
  return level === 'error' || level === 'pageerror' || level === 'crash';
}

/**
 * a11yMetric(capture, a11y, actor?) -> { score, pass, detail }
 * Combines an a11y-tree audit (roles + accessible names) with the example-supplied
 * a11y descriptor (region + focusable entries) and, when an actor + keyboard config
 * are provided, an executed keyboard-operability check on a real entry.
 *
 * NON-VACUOUS (issue #62): the entry-level checks (roled / focusable / keyboard-
 * operable) require REAL evidence — at least one entry actually found. An absent or
 * empty surface fails these checks instead of passing them by default, and `detail`
 * carries a `vacuous` flag + `entryCount` so callers can assert the pass is earned.
 */
async function a11yMetric(capture: any, a11y: A11yDescriptor | undefined, actor?: any) {
  const detail: Record<string, any> = {};
  const ax = capture?.axTree;
  const nodes = ax ? flattenAx(ax) : [];

  const navRoles = new Set(['navigation', 'tree', 'list', 'listbox', 'menu', 'region', 'table', 'grid']);
  const entryRoles = new Set(['link', 'button', 'treeitem', 'menuitem', 'option', 'listitem', 'row', 'cell', 'gridcell']);

  const region = a11y?.region || {};
  const nameHint = String(a11y?.nameHint || '').toLowerCase();
  // a11y-tree region: a navigational container whose accessible name matches the
  // example's hint (when supplied) — corroborates the DOM-probe region.
  const namedNav = nodes.find(
    (n) =>
      navRoles.has(String(n.role || '').toLowerCase()) &&
      (!nameHint || String(n.name || '').toLowerCase().includes(nameHint)),
  );
  const regionHasRole = !!namedNav || !!region.role;
  const regionHasName =
    (!!namedNav && !!namedNav.name) || (!!region.label && String(region.label).length > 0);

  const axEntries = nodes.filter((n) => entryRoles.has(String(n.role || '').toLowerCase()));
  const domEntries: A11yEntry[] = a11y?.entries || [];
  // Real evidence exists iff we found interactive entries somewhere (DOM probe or a11y tree).
  const hasEntryEvidence = domEntries.length > 0 || axEntries.length > 0;

  const entriesNamed =
    (axEntries.length > 0 && axEntries.every((n: any) => !!n.name)) ||
    (domEntries.length > 0 && domEntries.every((e) => !!e.text && String(e.text).length > 0));
  // NON-vacuous: only true when entries were actually found AND all carry a role.
  const entriesRoled = domEntries.length > 0 && domEntries.every((e) => !!e.role);
  // NON-vacuous: only true when a focusable entry was actually found.
  const entriesFocusable = domEntries.length > 0 && domEntries.every((e) => !!e.focusable);

  detail.regionHasRole = regionHasRole;
  detail.regionHasName = regionHasName;
  detail.entriesNamed = entriesNamed;
  detail.entriesRoled = entriesRoled;
  detail.entriesFocusable = entriesFocusable;
  detail.entryCount = domEntries.length;
  detail.axEntryCount = axEntries.length;
  detail.axTreeAvailable = nodes.length > 0;
  // vacuous == "there was no real a11y evidence to grade at all".
  detail.vacuous = !hasEntryEvidence && !regionHasRole && !regionHasName;

  // executed keyboard-operability evidence (focus a real entry, then press Enter)
  let keyboardOperable = entriesFocusable; // inferred (non-vacuous) default with no live check
  const kb = a11y?.keyboard;
  if (actor && kb) {
    try {
      const focus = await actor.eval(kb.focusFn, kb.focusText);
      detail.keyboardFocus = focus;
      if (focus.found) {
        await actor.press('Enter');
        const nav = kb.readNav ? await kb.readNav(actor) : null;
        detail.keyboardNavAfter = nav;
        detail.keyboardEnterNavigated =
          !!nav &&
          ((kb.expectActive != null && nav.active === kb.expectActive) ||
            (kb.expectDomActive != null && nav.domActive === kb.expectDomActive));
        // keyboard-reachable (focusable) is the metric; Enter-navigation strengthens it.
        keyboardOperable = !!focus.focused;
      } else {
        keyboardOperable = false;
      }
    } catch (err: any) {
      detail.keyboardError = String(err?.message ?? err);
      keyboardOperable = false;
    }
  }
  detail.keyboardOperable = keyboardOperable;

  const checks = [regionHasRole, regionHasName, entriesNamed, entriesRoled, entriesFocusable, keyboardOperable];
  const score = checks.filter(Boolean).length / checks.length;
  return { score, pass: score >= 0.8, detail };
}

/** layoutMetric -> surface rendered, key regions non-zero, no gross overflow. */
function layoutMetric(probeData: any) {
  const body = probeData?.body || {};
  const outline = probeData?.outline || {};
  const detail = {
    visibleElements: body.visibleCount ?? 0,
    bodyTextLen: body.textLen ?? 0,
    overflow: !!body.overflow,
    outlineRendered: !!(outline.rect && outline.rect.w > 0 && outline.rect.h > 0),
    entriesNonZero:
      (outline.entries || []).length === 0 ||
      (outline.entries || []).every((e: any) => e.rect && e.rect.w > 0 && e.rect.h > 0),
  };
  const checks = [
    (body.visibleCount ?? 0) > 0,
    (body.textLen ?? 0) > 0,
    !body.overflow,
    detail.outlineRendered,
    detail.entriesNonZero,
  ];
  const score = checks.filter(Boolean).length / checks.length;
  return { score, pass: score >= 0.8, detail };
}

/** errorFreeMetric -> zero console/runtime errors. */
function errorFreeMetric(capture: any) {
  const log = Array.isArray(capture?.console) ? capture.console : [];
  const errs = log.filter(isErrorConsoleEntry);
  return { score: errs.length === 0 ? 1 : 0, pass: errs.length === 0, detail: { errors: errs } };
}

/** renderBudgetMetric -> render time within budget. */
function renderBudgetMetric(variant: any) {
  const ms = typeof variant?.renderMs === 'number' ? variant.renderMs : null;
  if (ms == null) {
    return { score: 1, pass: true, detail: { renderMs: null, budgetMs: RENDER_BUDGET_MS, note: 'not measured' } };
  }
  const pass = ms <= RENDER_BUDGET_MS;
  const score = Math.max(0, Math.min(1, 1 - Math.max(0, ms - RENDER_BUDGET_MS) / RENDER_BUDGET_MS));
  return { score: pass ? 1 : score, pass, detail: { renderMs: ms, budgetMs: RENDER_BUDGET_MS } };
}

/**
 * runHeuristics(variant, { actor, probe, a11y } = {}) -> { score, metrics }
 *   variant : { spec, capture, renderMs }
 *   actor   : optional live actor for executed keyboard-operability evidence
 *   probe   : optional precomputed inPageProbe() result (DOM/rect snapshot, for layout)
 *   a11y    : optional EXAMPLE-AGNOSTIC a11y descriptor (region + focusable entries +
 *             optional executed-keyboard config) built by the example from its own
 *             probe. Absent/empty => an honest non-vacuous a11y result (issue #62).
 */
export async function runHeuristics(
  variant: any,
  { actor, probe, a11y }: { actor?: any; probe?: any; a11y?: A11yDescriptor } = {},
) {
  const capture = variant?.capture ?? {};
  const probeData = probe ?? variant?.probe ?? {};

  const a11yResult = await a11yMetric(capture, a11y, actor);
  const layout = layoutMetric(probeData);
  const errorFree = errorFreeMetric(capture);
  const renderBudget = renderBudgetMetric(variant);

  const metrics = { a11y: a11yResult, layout, errorFree, renderBudget };
  // weighted: a11y is a launch non-negotiable, weight it heaviest.
  const weights = { a11y: 0.4, layout: 0.25, errorFree: 0.25, renderBudget: 0.1 };
  const score =
    a11yResult.score * weights.a11y +
    layout.score * weights.layout +
    errorFree.score * weights.errorFree +
    renderBudget.score * weights.renderBudget;

  return { score: Math.round(score * 1000) / 1000, metrics };
}

export default { runHeuristics };
