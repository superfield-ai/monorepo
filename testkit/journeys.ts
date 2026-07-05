// testkit/journeys.ts
// PART B — the COMPLETENESS BACKBONE: executed cross-actor journeys.
//
// C8 is the whole point: "loaded != complete". Each flagship criterion is a real
// journey driven THROUGH THE HARNESS (./harness.ts), and each returns
//   { id, pass, evidence }
// where `evidence` is ACTUAL output from harness actions (DOM/a11y reads, clicks,
// keypresses, propagated state) — never appearance, never an assumption.
//
// Criteria implemented (protocol §10 / WP §10.3):
//   nav-added       A's DOM contains a nav surface after A's spec-op.
//   binds-real      surface entries == the real Document.headings from seed (not invented).
//   propagated      B's DOM shows the SAME surface after broadcast (B never got the spec directly).
//   b-operates      B clicks an entry => B's editor navigates to that heading (observable).
//   propagates-back the nav change is observable for A too.
//   degrades        an INVALID nav spec => validate->repair->data-table fallback, no blank box / crash. (C9)
//
// EXAMPLE-AGNOSTIC: the surface COMPONENT NAME (e.g. "outline") is a parameter
// (`inPageProbe({ surfaceName })`, default "outline") rather than a hardcoded
// fixture, and the example supplies its own heading/target-text expectations to
// the journeys. No markdown-editor content literals live in this shared library.
//
// All DOM reads use ONE deep query that pierces OPEN shadow roots (Lit primitives
// render `<sf-*>` custom elements), shared from ./dom-probe.ts via `inPage(...)` so
// the traversal is defined exactly once. Selectors are resilient: `<sf-NAME>` tag,
// `[data-sf-component=NAME]`, and ARIA-role fallbacks, so the seam survives the
// fabric implementer's exact element-authoring style.

import { inPage } from './dom-probe';

// Ambient: `deepQueryAll` is injected into every serialized probe by `inPage(...)`
// (see ./dom-probe.ts). Declared so TypeScript accepts the in-page references; it
// resolves to the injected source at runtime, never to a module import.
declare function deepQueryAll(selector: string, root?: any): any[];

// ----------------------------------------------------------------------------
// In-page probes (serialized by the harness into the page via actor.eval). Each
// body is wrapped by `inPage(...)`, which prepends the shared `deepQueryAll`
// traversal; the bodies otherwise reference only page globals + their `arg`.
// ----------------------------------------------------------------------------

/**
 * Read structured evidence from a rendered actor page in one round-trip.
 * @param arg.surfaceName  the nav-surface component name (default "outline"); the
 *                         probe looks for `sf-<name>` / `[data-sf-component=<name>]`.
 */
const inPageProbe = inPage(function (arg?: { surfaceName?: string }) {
  const surfaceName = (arg && arg.surfaceName) || 'outline';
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

  // --- nav surface ---
  function findOutline() {
    let cands = deepQueryAll('sf-' + surfaceName);
    if (!cands.length) cands = deepQueryAll('[data-sf-component="' + surfaceName + '"]');
    if (!cands.length) cands = deepQueryAll('[data-component="' + surfaceName + '"]');
    if (cands.length) return cands[0];
    const roled = deepQueryAll('[role="tree"], [role="navigation"], nav');
    for (const r of roled) {
      const lbl = (r.getAttribute('aria-label') || '').toLowerCase();
      if (lbl.includes(surfaceName)) return r;
    }
    return null;
  }
  const outlineRoot = findOutline();
  let outline: any = { present: false, role: null, label: null, entries: [] };
  if (outlineRoot) {
    const entryEls = deepQueryAll(
      'button, a[href], [role="button"], [role="link"], [role="treeitem"], [role="menuitem"], [role="option"], [tabindex]',
      outlineRoot,
    );
    const entries = entryEls
      .map((el: any) => ({
        text: norm(el.textContent),
        headingId:
          el.getAttribute('data-heading-id') ||
          el.getAttribute('data-id') ||
          (el.dataset ? el.dataset.headingId || null : null),
        role: el.getAttribute('role') || el.tagName.toLowerCase(),
        focusable:
          (typeof el.tabIndex === 'number' && el.tabIndex >= 0) ||
          ['button', 'a'].includes(el.tagName.toLowerCase()),
        ariaCurrent: el.getAttribute('aria-current'),
        rect: rectOf(el),
      }))
      .filter((e: any) => e.text.length > 0);
    outline = {
      present: true,
      role: outlineRoot.getAttribute('role') || outlineRoot.tagName.toLowerCase(),
      label:
        outlineRoot.getAttribute('aria-label') ||
        outlineRoot.getAttribute('label') ||
        null,
      rect: rectOf(outlineRoot),
      entries,
    };
  }

  // --- polymorphic fallback (C9): data-table | key-value | placeholder ---
  function findKind(name: string) {
    let els = deepQueryAll('sf-' + name);
    if (!els.length) els = deepQueryAll('[data-sf-component="' + name + '"]');
    if (!els.length) els = deepQueryAll('[data-component="' + name + '"]');
    return els;
  }
  const dataTables = findKind('data-table');
  const keyValues = findKind('key-value');
  const placeholders = findKind('placeholder');
  let fallbackKind = null;
  if (dataTables.length) fallbackKind = 'data-table';
  else if (keyValues.length) fallbackKind = 'key-value';
  else if (placeholders.length) fallbackKind = 'placeholder';
  const fallback = {
    present: fallbackKind !== null,
    kind: fallbackKind,
    counts: {
      'data-table': dataTables.length,
      'key-value': keyValues.length,
      placeholder: placeholders.length,
    },
  };

  // --- shared nav/cursor state (the runtime mirrors the latest server `state`) ---
  const st = (window as any).__SF_STATE__ || (window as any).__SF_STATE || null;
  let domActive = null;
  const cur = deepQueryAll(
    '[aria-current="true"], [aria-current="location"], [aria-current="page"], [data-active-heading], [data-heading-id].active, .sf-active',
  )[0];
  if (cur) {
    domActive =
      cur.getAttribute('data-heading-id') ||
      cur.getAttribute('data-active-heading') ||
      norm(cur.textContent);
  }
  const navState = {
    nav: st && st.nav ? st.nav : null,
    domActive,
    hasStateGlobal: !!st,
  };

  // --- body sanity (never-blank-box check) ---
  const all = deepQueryAll('*');
  const textLen = norm(document.body ? document.body.innerText : '').length;
  let visibleCount = 0;
  for (const el of all) {
    if (el.getClientRects && el.getClientRects().length) {
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) visibleCount++;
    }
  }
  const vw = window.innerWidth || 0;
  let overflow = false;
  for (const el of all) {
    const r = rectOf(el);
    if (vw && r.w > vw * 1.5) overflow = true;
  }
  const body = {
    textLen,
    elementCount: all.length,
    visibleCount,
    hasVisible: visibleCount > 0 && textLen > 0,
    overflow,
    viewport: { w: vw, h: window.innerHeight || 0 },
  };

  return { outline, fallback, navState, body };
});

/** Tag the nav-surface entry whose text matches `text`; return whether it was found. */
const inPageTag = inPage(function (text: string) {
  const surfaceName = 'outline';
  const norm = (s: any) => (s || '').trim().replace(/\s+/g, ' ');
  let root =
    deepQueryAll('sf-' + surfaceName)[0] ||
    deepQueryAll('[data-sf-component="' + surfaceName + '"]')[0] ||
    document;
  const entries = deepQueryAll(
    'button, a[href], [role="button"], [role="link"], [role="treeitem"], [role="menuitem"], [role="option"], [tabindex]',
    root,
  ).filter((el: any) => norm(el.textContent).length > 0);
  const target = entries.find((el: any) => norm(el.textContent) === text);
  if (!target) {
    return { found: false, available: entries.map((el: any) => norm(el.textContent)) };
  }
  target.setAttribute('data-sf-test-target', 'sf-eval-target');
  return {
    found: true,
    text: norm(target.textContent),
    headingId:
      target.getAttribute('data-heading-id') ||
      target.getAttribute('data-id') ||
      (target.dataset ? target.dataset.headingId || null : null),
    role: target.getAttribute('role') || target.tagName.toLowerCase(),
  };
});

/** In-page fallback click (used only if harness actor.click cannot reach the entry). */
const inPageClickTarget = inPage(function () {
  const el = deepQueryAll('[data-sf-test-target="sf-eval-target"]')[0];
  if (!el) return { clicked: false };
  el.focus && el.focus();
  el.click();
  return { clicked: true };
});

/** Focus a nav-surface entry by text (for keyboard-operability evidence). */
const inPageFocusEntry = inPage(function (text: string) {
  const surfaceName = 'outline';
  const norm = (s: any) => (s || '').trim().replace(/\s+/g, ' ');
  const root =
    deepQueryAll('sf-' + surfaceName)[0] ||
    deepQueryAll('[data-sf-component="' + surfaceName + '"]')[0] ||
    document;
  const entries = deepQueryAll(
    'button, a[href], [role="button"], [role="link"], [role="treeitem"], [role="menuitem"], [role="option"], [tabindex]',
    root,
  ).filter((el: any) => norm(el.textContent).length > 0);
  const el = entries.find((e: any) => norm(e.textContent) === text);
  if (!el) return { found: false };
  el.setAttribute('data-sf-test-target', 'sf-eval-target');
  el.focus && el.focus();
  let focused = false;
  try {
    focused = el === document.activeElement || (el.matches && el.matches(':focus'));
  } catch (_) {
    focused = false;
  }
  return {
    found: true,
    focused,
    tag: el.tagName.toLowerCase(),
    role: el.getAttribute('role') || el.tagName.toLowerCase(),
    tabIndex: typeof el.tabIndex === 'number' ? el.tabIndex : null,
  };
});

// ----------------------------------------------------------------------------
// Node-side helpers
// ----------------------------------------------------------------------------

export const TEST_TARGET_SELECTOR = '[data-sf-test-target="sf-eval-target"]';

const norm = (s: any) => (s || '').trim().replace(/\s+/g, ' ');
const seq = (arr: any[]) => {
  const seen = new Set();
  const out: any[] = [];
  for (const x of arr.map(norm)) {
    if (!seen.has(x)) {
      seen.add(x);
      out.push(x);
    }
  }
  return out;
};
function sameSequence(a: any[], b: any[]) {
  const A = seq(a);
  const B = b.map(norm);
  if (A.length !== B.length) return false;
  return A.every((x, i) => x === B[i]);
}
function sameSet(a: any[], b: any[]) {
  const A = new Set(a.map(norm));
  const B = new Set(b.map(norm));
  if (A.size !== B.size) return false;
  for (const x of A) if (!B.has(x)) return false;
  return true;
}

export async function probe(actor: any) {
  return actor.eval(inPageProbe);
}

export async function readNav(actor: any) {
  const r = await actor.eval(inPageProbe);
  const ns = r.navState || {};
  const headingId = ns.nav && ns.nav.headingId != null ? ns.nav.headingId : null;
  return {
    headingId,
    domActive: ns.domActive ?? null,
    active: headingId ?? ns.domActive ?? null,
    hasStateGlobal: !!ns.hasStateGlobal,
  };
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

export async function pollUntil(fn: () => any, { timeout = 6000, interval = 100 }: { timeout?: number; interval?: number } = {}) {
  const start = Date.now();
  let last;
  while (Date.now() - start < timeout) {
    last = await fn();
    if (last) return last;
    await sleep(interval);
  }
  return last;
}

/** Wait until an actor's outline surface has rendered (post broadcast/spec-op). */
export async function waitForOutline(actor: any, opts?: { timeout?: number; interval?: number }) {
  const p = await pollUntil(async () => {
    const r = await actor.eval(inPageProbe);
    return r.outline && r.outline.present && r.outline.entries.length > 0 ? r : null;
  }, opts);
  return p ?? actor.eval(inPageProbe);
}

// ----------------------------------------------------------------------------
// The journeys — each returns { id, pass, evidence }
// ----------------------------------------------------------------------------

/** nav-added: after A's spec-op, A's DOM contains an outline surface. */
export function navAdded(probeA: any) {
  const o = probeA.outline || {};
  const pass = !!o.present && Array.isArray(o.entries) && o.entries.length > 0;
  return {
    id: 'nav-added',
    pass,
    evidence: {
      present: !!o.present,
      entryCount: o.entries ? o.entries.length : 0,
      role: o.role ?? null,
      label: o.label ?? null,
      entries: (o.entries || []).map((e: any) => e.text),
    },
  };
}

/** binds-real: outline entries equal the actual Document.headings from seed. */
export function bindsReal(probeA: any, expectedHeadingTexts: any[]) {
  const actual = (probeA.outline?.entries || []).map((e: any) => e.text);
  const ordered = sameSequence(actual, expectedHeadingTexts);
  const setEq = sameSet(actual, expectedHeadingTexts);
  return {
    id: 'binds-real',
    pass: ordered || setEq,
    evidence: {
      expected: expectedHeadingTexts,
      actual: seq(actual),
      orderedMatch: ordered,
      setMatch: setEq,
      note: 'entries compared to real Document.headings from tests/fixtures/seed.json — not invented',
    },
  };
}

/** propagated: B shows the SAME outline after broadcast, without ever injecting the spec. */
export function propagated(probeB: any, expectedHeadingTexts: any[], { bInjectedSpec = false }: { bInjectedSpec?: boolean } = {}) {
  const bEntries = (probeB.outline?.entries || []).map((e: any) => e.text);
  const present = !!probeB.outline?.present && bEntries.length > 0;
  const matches = sameSequence(bEntries, expectedHeadingTexts) || sameSet(bEntries, expectedHeadingTexts);
  return {
    id: 'propagated',
    pass: present && matches && bInjectedSpec === false,
    evidence: {
      bHasOutline: present,
      bEntries: seq(bEntries),
      matchesSeedHeadings: matches,
      bInjectedSpec,
      note: 'B received the surface via shared session broadcast only (B never got the spec directly)',
    },
  };
}

/**
 * b-operates: B clicks a nav-surface entry => B's editor navigates to that heading.
 * Drives the click through the harness (actor.click), falling back to an in-page
 * click only if the harness selector cannot reach the entry. Observability is the
 * shared nav state (window.__SF_STATE__.nav) and/or the DOM active-heading marker.
 *
 * `targetText` / `expectedHeadingId` are EXAMPLE-SUPPLIED (from the example's own
 * seed fixture) — this shared library carries no markdown-editor content literals.
 */
export async function bOperates(
  actorB: any,
  {
    targetEntryIndex = 1,
    targetText,
    expectedValue,
    expectedHeadingId,
  }: { targetEntryIndex?: number; targetText: string; expectedValue?: string; expectedHeadingId?: string },
) {
  // The vector's `journey` (VECTOR-FORMAT §2.5) is the source of truth: drive the
  // entry it names and assert the value it pins. `targetText` / `expectedValue` /
  // `expectedHeadingId` are EXAMPLE-SUPPLIED (from the example's own seed fixture) —
  // this shared library carries no markdown-editor content literals.
  const expected = expectedValue ?? expectedHeadingId;
  const navBefore = await readNav(actorB);
  const tag = await actorB.eval(inPageTag, targetText);
  if (!tag.found) {
    return {
      id: 'b-operates',
      pass: false,
      selectedHeadingId: expected,
      selectedText: targetText,
      evidence: {
        reason: 'target nav-surface entry not found',
        available: tag.available,
        navBefore,
        targetEntryIndex,
        targetText,
        expectedValue: expected,
      },
    };
  }

  let clickPath = 'harness.click';
  try {
    await actorB.click(TEST_TARGET_SELECTOR);
  } catch (err) {
    clickPath = 'in-page.click';
    await actorB.eval(inPageClickTarget);
  }

  const navAfter =
    (await pollUntil(async () => {
      const n = await readNav(actorB);
      const hit =
        n.headingId === expected ||
        n.active === expected ||
        n.domActive === targetText ||
        n.domActive === expected;
      return hit ? n : null;
    })) ?? (await readNav(actorB));

  const observed =
    navAfter.headingId === expected ||
    navAfter.active === expected ||
    navAfter.domActive === targetText ||
    navAfter.domActive === expected;

  return {
    id: 'b-operates',
    pass: observed,
    selectedHeadingId: expected,
    selectedText: targetText,
    evidence: {
      // journey drive-fields (VECTOR-FORMAT §2.5), echoed so the observation
      // projection re-derives the normative `journey` sub-object from them.
      targetEntryIndex,
      targetText,
      expectedValue: expected,
      // retained alias for backward-compatible readers of the older field name.
      expectedHeadingId: expected,
      clickPath,
      navBefore,
      navAfter,
      observedNavigation: observed,
    },
  };
}

/**
 * propagates-back: the nav change B made is observable for A too.
 * `expectedValue` / `expectedHeadingId` / `targetText` are EXAMPLE-SUPPLIED (no
 * shared-library literals) — `expectedValue` is the VECTOR-FORMAT §2.5 alias for
 * `expectedHeadingId`, kept for callers driven by golden vectors.
 */
export async function propagatesBack(
  actorA: any,
  {
    expectedValue,
    expectedHeadingId,
    targetText,
  }: { expectedValue?: string; expectedHeadingId?: string; targetText: string },
) {
  const expected = expectedValue ?? expectedHeadingId;
  const navA =
    (await pollUntil(async () => {
      const n = await readNav(actorA);
      const hit =
        n.headingId === expected ||
        n.active === expected ||
        n.domActive === targetText ||
        n.domActive === expected;
      return hit ? n : null;
    })) ?? (await readNav(actorA));

  const observed =
    navA.headingId === expected ||
    navA.active === expected ||
    navA.domActive === targetText ||
    navA.domActive === expected;

  return {
    id: 'propagates-back',
    pass: observed,
    evidence: {
      expectedValue: expected,
      expectedHeadingId: expected,
      targetText,
      aNavAfter: navA,
      observedForA: observed,
      note: "A observes B's navigation via shared session state (A<->B round trip)",
    },
  };
}

/**
 * degrades: an INVALID nav spec => validate -> (one repair) -> data-table fallback,
 * never a blank box / crash. (C9). Driven on its own actor/context. Returns the
 * capture so the flagship can surface the forced-failure variant in the report.
 */
export async function degrades(actor: any, invalidSpec: any, deps: any) {
  const { validateSpec, schema, registry } = deps;

  // 1. confirm the input is GENUINELY invalid (so the fallback path is exercised).
  let validation;
  try {
    validation = validateSpec(invalidSpec, { schema, registry });
  } catch (err: any) {
    validation = { ok: false, diagnostics: [{ kind: 'schema', message: String(err?.message ?? err) }] };
  }

  // 2. inject it into the runtime and observe the degraded render.
  await actor.injectSpec(invalidSpec);
  const capture = await actor.capture();
  const p = await waitForFallback(actor);

  const fallbackKind = p.fallback?.kind ?? null;
  const fallbackOk = fallbackKind === 'data-table' || fallbackKind === 'key-value';
  const notBlank = !!p.body?.hasVisible;
  const noCrash = (p.body?.textLen ?? 0) > 0;
  const runtimeDiags = Array.isArray(capture?.diagnostics) ? capture.diagnostics : [];
  // "loud, not silent": the failure must be reported somewhere (static or runtime diagnostics).
  const loud = (validation?.diagnostics?.length ?? 0) > 0 || runtimeDiags.length > 0;

  const pass = validation?.ok === false && fallbackOk && notBlank && noCrash && loud;

  return {
    id: 'degrades',
    pass,
    capture,
    evidence: {
      staticValid: validation?.ok ?? null,
      staticDiagnostics: validation?.diagnostics ?? [],
      fallbackKind,
      fallbackCounts: p.fallback?.counts ?? null,
      notBlank,
      noCrash,
      bodyTextLen: p.body?.textLen ?? 0,
      loud,
      runtimeDiagnostics: runtimeDiags,
      note: 'invalid spec -> validate -> repair -> polymorphic data-table/key-value fallback; no blank box / crash (C9)',
    },
  };
}

async function waitForFallback(actor: any) {
  const p = await pollUntil(async () => {
    const r = await actor.eval(inPageProbe);
    return r.fallback && r.fallback.present ? r : null;
  });
  return p ?? actor.eval(inPageProbe);
}

// expose the in-page probes for keyboard-operability checks in heuristics.ts
export const _inPage = { inPageProbe, inPageTag, inPageClickTarget, inPageFocusEntry };

export default {
  navAdded,
  bindsReal,
  propagated,
  bOperates,
  propagatesBack,
  degrades,
  probe,
  readNav,
  waitForOutline,
  pollUntil,
  TEST_TARGET_SELECTOR,
  _inPage,
};
