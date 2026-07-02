// examples/operator-console/tests/journeys.ts
//
// The Operator Console PRODUCT's completeness backbone: executed cross-actor
// journeys, LOCAL to this example (scope: testkit/ journeys are reused UNCHANGED;
// console-specific journeys live here). Each criterion is a real journey driven
// THROUGH the harness and returns { id, pass, evidence } where `evidence` is
// ACTUAL output from harness actions (deep DOM/a11y reads, a real row click, and
// propagated shared session state) — never appearance, never an assumption (C8).
//
// Criteria (docs/prd.md §2 Operator Console; C8/C13):
//   console-rendered  A's DOM shows the console after A's spec-op: a "Variants"
//                     data-table bound to the seeded Variant rows plus the run
//                     summary key-value.
//   binds-variants    the Variants data-table rows EQUAL the real seeded Variant
//                     names from tests/fixtures/seed.json (not invented) (C4).
//   grades-bound      the "Grades" data-table renders the seeded Grade rows.
//   propagated        B shows the SAME console + Variant rows after broadcast,
//                     without ever injecting the spec (cross-actor observation).
//   b-operates        B clicks a Variant row => the shared operator cursor moves
//                     to that variant id (an observable operation) (cross-actor).
//   propagates-back   that operation is observable for A too (A<->B round trip).
//
// All DOM reads pierce OPEN shadow roots (the Lit primitives render `<sf-*>` custom
// elements whose table rows/buttons live in shadow DOM).

// ----------------------------------------------------------------------------
// In-page probes (serialized into the page via actor.eval). MUST be fully
// self-contained: no module-scope references, all helpers inlined.
// ----------------------------------------------------------------------------

/** Read structured console evidence from a rendered actor page in one round-trip. */
function inPageConsoleProbe() {
  function deepQueryAll(selector: string, root?: any) {
    root = root || document;
    const out: any[] = [];
    const seen = new Set();
    const walk = (node: any) => {
      let found: any[] = [];
      try {
        found = node.querySelectorAll ? Array.from(node.querySelectorAll(selector)) : [];
      } catch (_) {
        found = [];
      }
      for (const el of found) {
        if (!seen.has(el)) {
          seen.add(el);
          out.push(el);
        }
      }
      const all = node.querySelectorAll ? node.querySelectorAll('*') : [];
      for (const el of all) if (el.shadowRoot) walk(el.shadowRoot);
      if (node.shadowRoot) walk(node.shadowRoot);
    };
    walk(root);
    return out;
  }
  function norm(s: any) {
    return (s || '').trim().replace(/\s+/g, ' ');
  }
  function rectOf(el: any) {
    try {
      const r = el.getBoundingClientRect();
      return { x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.width), h: Math.round(r.height) };
    } catch (_) {
      return { x: 0, y: 0, w: 0, h: 0 };
    }
  }

  // --- data-tables (variants / grades / any fallback table) ---
  function readTables() {
    let els = deepQueryAll('sf-data-table');
    if (!els.length) els = deepQueryAll('[data-sf-component="data-table"]');
    return els.map((host: any) => {
      const table = deepQueryAll('table', host)[0] || null;
      const ariaLabel =
        (table && table.getAttribute('aria-label')) ||
        host.getAttribute('aria-label') ||
        null;
      const caption = table ? norm((deepQueryAll('caption', host)[0] || {}).textContent) : '';
      const cols = deepQueryAll('thead th', host).map((th: any) => norm(th.textContent));
      const bodyRows = deepQueryAll('tbody tr', host);
      const rows = bodyRows.map((tr: any) => {
        const cells = deepQueryAll('td', tr).map((td: any) => norm(td.textContent));
        return { first: cells[0] || '', cells };
      });
      const rowButtons = deepQueryAll('button', host).map((b: any) => norm(b.textContent)).filter(Boolean);
      return {
        label: caption || ariaLabel || '',
        ariaLabel,
        caption,
        columns: cols,
        rows,
        rowButtons,
        isFallback: table ? table.hasAttribute('data-fallback') || host.hasAttribute('data-fallback') : false,
        rect: rectOf(host),
      };
    });
  }
  const tables = readTables();

  // --- key-value (run summary) ---
  let kvEls = deepQueryAll('sf-key-value');
  if (!kvEls.length) kvEls = deepQueryAll('[data-sf-component="key-value"]');
  const keyValues = kvEls.map((host: any) => {
    const keys = deepQueryAll('dt', host).map((dt: any) => norm(dt.textContent));
    const vals = deepQueryAll('dd', host).map((dd: any) => norm(dd.textContent));
    const label = norm((deepQueryAll('.label', host)[0] || {}).textContent);
    return { label, keys, vals, present: keys.length > 0 };
  });

  // --- heading ---
  const headings = deepQueryAll('sf-heading, h1, h2, h3').map((h: any) => norm(h.textContent)).filter(Boolean);

  // --- shared operator cursor (session nav, mirrored on window) ---
  const st = (window as any).__SF_STATE__ || null;
  const navDocId = st && st.nav ? (st.nav.docId ?? null) : null;

  // --- polymorphic fallback presence (C9) ---
  const placeholders = deepQueryAll('sf-placeholder, [data-sf-component="placeholder"]');
  let fallbackKind: string | null = null;
  if (tables.some((t) => t.isFallback)) fallbackKind = 'data-table';
  else if (kvEls.length && tables.length === 0) fallbackKind = 'key-value';
  else if (placeholders.length) fallbackKind = 'placeholder';

  // --- body sanity (never-blank-box) ---
  const all = deepQueryAll('*');
  const textLen = norm(document.body ? document.body.innerText : '').length;
  let visibleCount = 0;
  for (const el of all) {
    if (el.getClientRects && el.getClientRects().length) {
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) visibleCount++;
    }
  }
  const body = {
    textLen,
    elementCount: all.length,
    visibleCount,
    hasVisible: visibleCount > 0 && textLen > 0,
    viewport: { w: window.innerWidth || 0, h: window.innerHeight || 0 },
  };

  return { tables, keyValues, headings, navDocId, hasStateGlobal: !!st, fallback: { kind: fallbackKind }, body };
}

/** Tag the Variant-table row button whose text matches `name`; report if found. */
function inPageTagVariantRow(name: string) {
  function deepQueryAll(selector: string, root?: any) {
    root = root || document;
    const out: any[] = [];
    const seen = new Set();
    const walk = (node: any) => {
      let found: any[] = [];
      try {
        found = node.querySelectorAll ? Array.from(node.querySelectorAll(selector)) : [];
      } catch (_) {
        found = [];
      }
      for (const el of found) {
        if (!seen.has(el)) {
          seen.add(el);
          out.push(el);
        }
      }
      const all = node.querySelectorAll ? node.querySelectorAll('*') : [];
      for (const el of all) if (el.shadowRoot) walk(el.shadowRoot);
      if (node.shadowRoot) walk(node.shadowRoot);
    };
    walk(root);
    return out;
  }
  const norm = (s: any) => (s || '').trim().replace(/\s+/g, ' ');
  const buttons = deepQueryAll('button').filter((b: any) => norm(b.textContent).length > 0);
  const target = buttons.find((b: any) => norm(b.textContent) === name);
  if (!target) {
    return { found: false, available: buttons.map((b: any) => norm(b.textContent)) };
  }
  target.setAttribute('data-sf-test-target', 'sf-console-target');
  return { found: true, text: norm(target.textContent) };
}

/** In-page fallback click (only if the harness selector cannot reach the row). */
function inPageClickTagged() {
  function deepQueryAll(selector: string) {
    const out: any[] = [];
    const walk = (node: any) => {
      let found: any[] = [];
      try {
        found = node.querySelectorAll ? Array.from(node.querySelectorAll(selector)) : [];
      } catch (_) {
        found = [];
      }
      out.push(...found);
      const all = node.querySelectorAll ? node.querySelectorAll('*') : [];
      for (const el of all) if (el.shadowRoot) walk(el.shadowRoot);
      if (node.shadowRoot) walk(node.shadowRoot);
    };
    walk(document);
    return out;
  }
  const el = deepQueryAll('[data-sf-test-target="sf-console-target"]')[0];
  if (!el) return { clicked: false };
  el.focus && el.focus();
  el.click();
  return { clicked: true };
}

// ----------------------------------------------------------------------------
// Node-side helpers
// ----------------------------------------------------------------------------

export const CONSOLE_TARGET_SELECTOR = '[data-sf-test-target="sf-console-target"]';

const norm = (s: any) => (s || '').trim().replace(/\s+/g, ' ');
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

function sameSet(a: any[], b: any[]) {
  const A = new Set(a.map(norm));
  const B = new Set(b.map(norm));
  if (A.size !== B.size) return false;
  for (const x of A) if (!B.has(x)) return false;
  return true;
}

export async function pollUntil(
  fn: () => any,
  { timeout = 6000, interval = 100 }: { timeout?: number; interval?: number } = {},
) {
  const start = Date.now();
  let last;
  while (Date.now() - start < timeout) {
    last = await fn();
    if (last) return last;
    await sleep(interval);
  }
  return last;
}

export async function consoleProbe(actor: any) {
  return actor.eval(inPageConsoleProbe);
}

/** Locate the Variants data-table in a probe (caption/label contains "Variant"). */
function variantsTable(probe: any) {
  const tables = probe?.tables || [];
  return (
    tables.find((t: any) => /variant/i.test(t.caption || '') || /variant/i.test(t.ariaLabel || '')) ||
    null
  );
}
function gradesTable(probe: any) {
  const tables = probe?.tables || [];
  return (
    tables.find((t: any) => /grade/i.test(t.caption || '') || /grade/i.test(t.ariaLabel || '')) ||
    null
  );
}

/** Wait until the actor's console surface (a Variants data-table with rows) has rendered. */
export async function waitForConsole(actor: any, opts?: { timeout?: number; interval?: number }) {
  const p = await pollUntil(async () => {
    const r = await actor.eval(inPageConsoleProbe);
    const vt = variantsTable(r);
    return vt && vt.rows.length > 0 ? r : null;
  }, opts);
  return p ?? actor.eval(inPageConsoleProbe);
}

// ----------------------------------------------------------------------------
// The journeys — each returns { id, pass, evidence }
// ----------------------------------------------------------------------------

/** console-rendered: A's DOM shows the console (Variants data-table + run summary). */
export function consoleRendered(probe: any) {
  const vt = variantsTable(probe);
  const hasHeading = (probe?.headings || []).some((h: string) => /operator console/i.test(h));
  const hasSummary = (probe?.keyValues || []).some((k: any) => k.present);
  const rows = vt ? vt.rows.length : 0;
  const pass = !!vt && rows > 0 && hasHeading && hasSummary;
  return {
    id: 'console-rendered',
    pass,
    evidence: {
      hasHeading,
      hasSummary,
      variantsTablePresent: !!vt,
      variantRowCount: rows,
      variantColumns: vt ? vt.columns : [],
      variantTableAriaLabel: vt ? vt.ariaLabel : null,
    },
  };
}

/** binds-variants: the Variants data-table rows equal the real seeded Variant names. */
export function bindsVariants(probe: any, expectedNames: string[]) {
  const vt = variantsTable(probe);
  const actual = vt ? vt.rowButtons.length ? vt.rowButtons : vt.rows.map((r: any) => r.first) : [];
  const matches = sameSet(actual, expectedNames);
  return {
    id: 'binds-variants',
    pass: !!vt && matches,
    evidence: {
      expected: expectedNames,
      actual,
      setMatch: matches,
      note: 'rows compared to real Variant names from tests/fixtures/seed.json (seeded, not invented)',
    },
  };
}

/** grades-bound: the Grades data-table renders the seeded Grade rows. */
export function gradesBound(probe: any, expectedGradeCount: number) {
  const gt = gradesTable(probe);
  const rows = gt ? gt.rows.length : 0;
  return {
    id: 'grades-bound',
    pass: !!gt && rows === expectedGradeCount && rows > 0,
    evidence: { present: !!gt, rowCount: rows, expectedGradeCount, columns: gt ? gt.columns : [] },
  };
}

/** propagated: B shows the SAME console + Variant rows after broadcast (B never injected). */
export function propagated(probeB: any, expectedNames: string[], { bInjectedSpec = false } = {}) {
  const vt = variantsTable(probeB);
  const actual = vt ? (vt.rowButtons.length ? vt.rowButtons : vt.rows.map((r: any) => r.first)) : [];
  const present = !!vt && actual.length > 0;
  const matches = sameSet(actual, expectedNames);
  return {
    id: 'propagated',
    pass: present && matches && bInjectedSpec === false,
    evidence: {
      bHasConsole: present,
      bVariantRows: actual,
      matchesSeededVariants: matches,
      bInjectedSpec,
      note: 'B received the console via shared session broadcast only (B never got the spec directly)',
    },
  };
}

/**
 * b-operates: B clicks a Variant row => the shared operator cursor (session nav)
 * moves to that variant id, observed for B. Driven through the harness (actor.click),
 * falling back to an in-page click only if the harness selector cannot reach the row.
 */
export async function bOperates(
  actorB: any,
  { targetName, expectedVariantId }: { targetName: string; expectedVariantId: string },
) {
  const before = await actorB.eval(inPageConsoleProbe);
  const tag = await actorB.eval(inPageTagVariantRow, targetName);
  if (!tag.found) {
    return {
      id: 'b-operates',
      pass: false,
      selectedVariantId: expectedVariantId,
      evidence: { reason: 'target variant row not found', available: tag.available, navBefore: before.navDocId },
    };
  }

  let clickPath = 'harness.click';
  try {
    await actorB.click(CONSOLE_TARGET_SELECTOR);
  } catch (_) {
    clickPath = 'in-page.click';
    await actorB.eval(inPageClickTagged);
  }

  const after =
    (await pollUntil(async () => {
      const r = await actorB.eval(inPageConsoleProbe);
      return r.navDocId === expectedVariantId ? r : null;
    })) ?? (await actorB.eval(inPageConsoleProbe));

  const observed = after.navDocId === expectedVariantId;
  return {
    id: 'b-operates',
    pass: observed,
    selectedVariantId: expectedVariantId,
    evidence: {
      targetName,
      expectedVariantId,
      clickPath,
      navBefore: before.navDocId,
      navAfter: after.navDocId,
      observedOperation: observed,
    },
  };
}

/** propagates-back: the operation B performed is observable for A too (A<->B round trip). */
export async function propagatesBack(actorA: any, { expectedVariantId }: { expectedVariantId: string }) {
  const after =
    (await pollUntil(async () => {
      const r = await actorA.eval(inPageConsoleProbe);
      return r.navDocId === expectedVariantId ? r : null;
    })) ?? (await actorA.eval(inPageConsoleProbe));

  const observed = after.navDocId === expectedVariantId;
  return {
    id: 'propagates-back',
    pass: observed,
    evidence: {
      expectedVariantId,
      aNavAfter: after.navDocId,
      observedForA: observed,
      note: "A observes B's variant selection via shared session state (A<->B round trip)",
    },
  };
}

export const _inPage = { inPageConsoleProbe, inPageTagVariantRow, inPageClickTagged };

export default {
  consoleProbe,
  waitForConsole,
  consoleRendered,
  bindsVariants,
  gradesBound,
  propagated,
  bOperates,
  propagatesBack,
  pollUntil,
  CONSOLE_TARGET_SELECTOR,
};
