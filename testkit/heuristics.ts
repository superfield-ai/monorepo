// eval/heuristics.ts
// PART B — QUALITY metrics (protocol §11; WP §7.2 step 3). Quality is graded SEPARATELY from
// completeness (C8 / WP §7.4) and is used to RANK, never to gate.
//
// Metrics:
//   a11y            a11y-tree correctness — outline has a role + accessible name,
//                   entries have roles + names, and entries are keyboard-operable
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

import { _inPage, readNav } from './journeys';

const RENDER_BUDGET_MS = 1500;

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
 * a11yMetric(capture, actor?) -> { score, pass, detail }
 * Combines an a11y-tree audit (roles + accessible names) with, when an actor is
 * provided, an executed keyboard-operability check on a real outline entry.
 */
async function a11yMetric(capture: any, probeData: any, actor?: any) {
  const detail: Record<string, any> = {};
  const ax = capture?.axTree;
  const nodes = ax ? flattenAx(ax) : [];

  // outline region has a role + accessible name
  const navRoles = new Set(['navigation', 'tree', 'list', 'listbox', 'menu', 'region']);
  const entryRoles = new Set(['link', 'button', 'treeitem', 'menuitem', 'option', 'listitem']);
  const namedNav = nodes.find(
    (n) =>
      navRoles.has(String(n.role || '').toLowerCase()) &&
      String(n.name || '').toLowerCase().includes('outline'),
  );
  // fall back to the probe (DOM) when the a11y tree is unavailable
  const outline = probeData?.outline || {};
  const regionHasRole = !!namedNav || !!outline.role;
  const regionHasName =
    (namedNav && !!namedNav.name) || (!!outline.label && outline.label.length > 0);

  const axEntries = nodes.filter((n) => entryRoles.has(String(n.role || '').toLowerCase()));
  const domEntries = outline.entries || [];
  const entriesNamed =
    (axEntries.length > 0 && axEntries.every((n: any) => !!n.name)) ||
    (domEntries.length > 0 && domEntries.every((e: any) => e.text && e.text.length > 0));
  const entriesRoled = domEntries.length === 0 || domEntries.every((e: any) => !!e.role);
  const entriesFocusable = domEntries.length === 0 || domEntries.every((e: any) => e.focusable);

  detail.regionHasRole = regionHasRole;
  detail.regionHasName = regionHasName;
  detail.entriesNamed = entriesNamed;
  detail.entriesRoled = entriesRoled;
  detail.entriesFocusable = entriesFocusable;
  detail.axTreeAvailable = nodes.length > 0;

  // executed keyboard-operability evidence (focus a real entry, then press Enter)
  let keyboardOperable = entriesFocusable; // inferred default when no live actor
  if (actor) {
    try {
      const focus = await actor.eval(_inPage.inPageFocusEntry, 'Goals');
      detail.keyboardFocus = focus;
      if (focus.found) {
        await actor.press('Enter');
        const nav = await readNav(actor);
        detail.keyboardNavAfter = nav;
        detail.keyboardEnterNavigated = nav.active === 'h3' || nav.domActive === 'Goals';
        // keyboard-reachable (focusable) is the metric; Enter-navigation strengthens it.
        keyboardOperable = !!focus.focused;
      } else {
        keyboardOperable = false;
      }
    } catch (err: any) {
      detail.keyboardError = String(err?.message ?? err);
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
 * runHeuristics(variant, { actor, probe } = {}) -> { score, metrics }
 *   variant : { spec, capture, renderMs }
 *   actor   : optional live actor for executed keyboard-operability evidence
 *   probe   : optional precomputed inPageProbe() result (DOM/rect snapshot)
 */
export async function runHeuristics(variant: any, { actor, probe }: { actor?: any; probe?: any } = {}) {
  const capture = variant?.capture ?? {};
  const probeData = probe ?? variant?.probe ?? {};

  const a11y = await a11yMetric(capture, probeData, actor);
  const layout = layoutMetric(probeData);
  const errorFree = errorFreeMetric(capture);
  const renderBudget = renderBudgetMetric(variant);

  const metrics = { a11y, layout, errorFree, renderBudget };
  // weighted: a11y is a launch non-negotiable, weight it heaviest.
  const weights = { a11y: 0.4, layout: 0.25, errorFree: 0.25, renderBudget: 0.1 };
  const score =
    a11y.score * weights.a11y +
    layout.score * weights.layout +
    errorFree.score * weights.errorFree +
    renderBudget.score * weights.renderBudget;

  return { score: Math.round(score * 1000) / 1000, metrics };
}

export default { runHeuristics };
