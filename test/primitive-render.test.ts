// test/primitive-render.test.ts — render coverage for the eight primitives that
// were REGISTERED but never MOUNTED by any browser test (issue #51).
//
// fabric/registry.js declares 19 primitives, but before this spec only
// outline / data-table / key-value / heading / list / markdown-* were ever mounted
// by a browser journey. The remaining eight — chart, form, field, badge, tree,
// timeline, grid, container — had their render/inference/a11y logic (chart.js
// inferSeries, form.js _fields + field.js enum-select, nav.js tree recursion +
// timeline entries, layout.js grid/container, text.js badge) IMPORTED via
// primitives/index.js but NEVER EXECUTED in clean CI. A regression that broke any
// of them would ship green.
//
// This spec closes that gap: it boots the REAL server + REAL fabric runtime through
// the headless-Chromium harness (testkit/harness.ts), mounts ONE spec whose desktop
// surface composes all eight primitives, and asserts each renders its DEFINING
// semantic structure. Every assertion is semantic per docs/protocol.md §10 — mounted
// primitives (light-DOM <sf-*> tags), a11y roles read from each primitive's (open)
// shadow root, and BOUND data (chart series inferred from session.grades, tree nodes
// from session.tasks, timeline entries from session.variants) — never pixels.
//
// The subjects under test are the primitives THEMSELVES (fabric/primitives/*.js),
// untouched by this diff — this is a pure TEST addition (issue #51 scope: change no
// primitive implementation unless a real defect is found).
//
// LOUD, never a false green (test-coverage invariant #1): there is NO test-modifier
// or skip branch anywhere below. If Chromium or the server is unavailable, start()/
// launch()/openActor()/waitFor throw and this file FAILS — a missing runtime resource
// can never yield exit-0 here. CI (.github/workflows/ci.yml `test` job) installs
// Chromium (`playwright install --with-deps chromium`) and runs the full vitest suite
// with SF_LLM_PROVIDER=off (vitest.config.js, passWithNoTests:false), so this
// browser-driven spec really executes in CI with a >0 executed count (invariant #2).
import { describe, it, expect, beforeAll, afterAll } from 'vitest';
import { fileURLToPath } from 'node:url';

import { start } from '../server/index';
import { Harness } from '../testkit/harness';
import type { Actor } from '../testkit/harness';

const projectDir = fileURLToPath(new URL('./fixtures/primitive-render/', import.meta.url));

/**
 * Semantic render probe (docs/protocol.md §10): read, entirely from the page, each of
 * the eight primitives' distinctive rendered structure. It queries the light-DOM
 * <sf-*> tags mounted under #app and the a11y roles / bound values inside each
 * primitive's OPEN shadow root — never pixels, never DOM-literal snapshots.
 */
function eightPrimitiveProbe() {
  const app = document.getElementById('app')!;
  const q = (sel: string) => app.querySelector(sel) as any;

  // --- chart (chart.js inferSeries over the bound session.grades array) ---
  const chart = q('sf-chart');
  const chartRoot = chart && chart.shadowRoot;
  const chartBars = chartRoot ? chartRoot.querySelectorAll('.bar').length : 0;
  const chartFigureRole = chartRoot
    ? (chartRoot.querySelector('figure') || {}).getAttribute?.('role') ?? null
    : null;
  // sr-only data table rows = one per inferred series point (the executed inference).
  const chartSeriesRows = chartRoot
    ? chartRoot.querySelectorAll('table tbody tr').length
    : 0;
  const chartBoundLen = Array.isArray(chart && chart.value) ? chart.value.length : null;

  // --- form (form.js _fields renders one labelled input per declared field) ---
  const form = q('sf-form');
  const formRoot = form && form.shadowRoot;
  const formFieldInputs = formRoot
    ? formRoot.querySelectorAll('form .field input').length
    : 0;
  const formFieldLabels = formRoot ? formRoot.querySelectorAll('form .field label').length : 0;
  const formHasFormRole = !!(formRoot && formRoot.querySelector('form'));

  // --- field (field.js enum branch renders an accessible <select>) ---
  const field = q('sf-field');
  const fieldRoot = field && field.shadowRoot;
  const fieldSelect = fieldRoot ? fieldRoot.querySelector('select') : null;
  const fieldOptionCount = fieldSelect ? fieldSelect.querySelectorAll('option').length : 0;
  const fieldHasLabel = !!(fieldRoot && fieldRoot.querySelector('label'));

  // --- badge (text.js SfBadge renders its text with role="status") ---
  const badge = q('sf-badge');
  const badgeRoot = badge && badge.shadowRoot;
  const badgeEl = badgeRoot ? badgeRoot.querySelector('.badge') : null;
  const badgeRole = badgeEl ? badgeEl.getAttribute('role') : null;
  const badgeText = badgeEl ? badgeEl.textContent!.trim() : null;

  // --- tree (nav.js SfTree recurses nested children) ---
  const tree = q('sf-tree');
  const treeRoot = tree && tree.shadowRoot;
  const treeRoleEl = treeRoot ? treeRoot.querySelector('[role="tree"]') : null;
  const treeItems = treeRoot ? treeRoot.querySelectorAll('[role="treeitem"]').length : 0;
  // A treeitem that itself CONTAINS a nested group proves the recursion executed.
  const treeNestedGroups = treeRoot
    ? Array.from(treeRoot.querySelectorAll('[role="treeitem"]')).filter(
        (li: any) => li.querySelector('[role="group"]'),
      ).length
    : 0;
  const treeExpanded = treeRoot
    ? treeRoot.querySelectorAll('[role="treeitem"][aria-expanded="true"]').length
    : 0;

  // --- timeline (nav.js SfTimeline renders one entry per bound item) ---
  const timeline = q('sf-timeline');
  const tlRoot = timeline && timeline.shadowRoot;
  const tlOl = tlRoot ? tlRoot.querySelector('ol[role="list"]') : null;
  const tlEntries = tlRoot ? tlRoot.querySelectorAll('li[role="listitem"]').length : 0;
  const tlWhenLabels = tlRoot ? tlRoot.querySelectorAll('.when').length : 0;
  const tlBoundLen = Array.isArray(timeline && timeline.value) ? timeline.value.length : null;

  // --- grid (layout.js SfGrid: a css grid wrapping its slotted children) ---
  const grid = q('sf-grid');
  const gridRoot = grid && grid.shadowRoot;
  const gridBox = gridRoot ? gridRoot.querySelector('.grid') : null;
  const gridCols = gridBox ? gridBox.getAttribute('style') || '' : '';
  const gridSlottedChildren = grid
    ? Array.from(grid.children).filter((c: any) => c.tagName.toLowerCase().startsWith('sf-')).length
    : 0;

  // --- container (layout.js SfContainer: a role="group" section wrapping children) ---
  const container = q('sf-container');
  const containerRoot = container && container.shadowRoot;
  const containerSection = containerRoot ? containerRoot.querySelector('section[role="group"]') : null;
  const containerSlottedBadge = !!(container && container.querySelector('sf-badge'));

  // Which of the eight <sf-*> tags mounted under #app at all.
  const mounted = ['sf-chart', 'sf-form', 'sf-field', 'sf-badge', 'sf-tree', 'sf-timeline', 'sf-grid', 'sf-container']
    .filter((t) => !!q(t));

  return {
    heal: app.dataset.heal || null,
    mounted,
    chart: { bars: chartBars, figureRole: chartFigureRole, seriesRows: chartSeriesRows, boundLen: chartBoundLen },
    form: { inputs: formFieldInputs, labels: formFieldLabels, hasForm: formHasFormRole },
    field: { hasSelect: !!fieldSelect, options: fieldOptionCount, hasLabel: fieldHasLabel },
    badge: { role: badgeRole, text: badgeText },
    tree: { hasTreeRole: !!treeRoleEl, items: treeItems, nestedGroups: treeNestedGroups, expanded: treeExpanded },
    timeline: { hasOl: !!tlOl, entries: tlEntries, whenLabels: tlWhenLabels, boundLen: tlBoundLen },
    grid: { hasGridBox: !!gridBox, style: gridCols, slottedChildren: gridSlottedChildren },
    container: { hasSection: !!containerSection, slottedBadge: containerSlottedBadge },
  };
}

/** Resolve once all eight primitives have mounted AND rendered their shadow content. */
async function waitForAllPrimitives(actor: Actor) {
  await actor.waitFor(() => {
    const app = document.getElementById('app');
    if (!app) return false;
    const chart: any = app.querySelector('sf-chart');
    const field: any = app.querySelector('sf-field');
    const tree: any = app.querySelector('sf-tree');
    const timeline: any = app.querySelector('sf-timeline');
    const form: any = app.querySelector('sf-form');
    // Every one of the eight tags is present…
    const allMounted = [
      'sf-chart', 'sf-form', 'sf-field', 'sf-badge',
      'sf-tree', 'sf-timeline', 'sf-grid', 'sf-container',
    ].every((t) => !!app.querySelector(t));
    if (!allMounted) return false;
    // …and the data-driven ones have actually rendered their (async Lit) shadow output.
    const chartReady = !!(chart && chart.shadowRoot && chart.shadowRoot.querySelector('.bar'));
    const fieldReady = !!(field && field.shadowRoot && field.shadowRoot.querySelector('select'));
    const treeReady = !!(tree && tree.shadowRoot && tree.shadowRoot.querySelector('[role="treeitem"]'));
    const tlReady = !!(timeline && timeline.shadowRoot && timeline.shadowRoot.querySelector('li[role="listitem"]'));
    const formReady = !!(form && form.shadowRoot && form.shadowRoot.querySelector('form .field input'));
    return chartReady && fieldReady && treeReady && tlReady && formReady;
  });
}

let server: any;
let harness: Harness;
let actor: Actor;
let probe: any;

beforeAll(async () => {
  server = await start({ port: 0, projectDir });
  harness = await Harness.launch({ baseUrl: server.url });
  actor = await harness.openActor({ session: 'primitive-render', actor: 'A', role: 'editor' });
  await waitForAllPrimitives(actor);
  probe = await actor.eval(eightPrimitiveProbe);
}, 120000);

afterAll(async () => {
  await harness?.close().catch(() => {});
  await server?.close?.().catch?.(() => {});
});

describe('render coverage for the eight never-mounted primitives (executed, docs/protocol.md §10)', () => {
  it('mounts a clean (heal="valid") surface composing all eight primitives', () => {
    // A degrade to the data-table fallback would mean the spec never validated and the
    // primitives never rendered — assert the clean render path explicitly.
    expect(probe.heal).toBe('valid');
    expect(probe.mounted.sort()).toEqual(
      ['sf-badge', 'sf-chart', 'sf-container', 'sf-field', 'sf-form', 'sf-grid', 'sf-timeline', 'sf-tree'].sort(),
    );
  });

  it('chart: infers >=1 series from the bound data and renders a role="img" figure', () => {
    expect(probe.chart.figureRole).toBe('img');
    expect(probe.chart.boundLen).toBe(3); // session.grades seeded three points
    expect(probe.chart.bars).toBe(3); // one bar per inferred series point
    expect(probe.chart.seriesRows).toBe(3); // accessible data-table mirrors the series
  });

  it('form: renders one labelled input per declared field', () => {
    expect(probe.form.hasForm).toBe(true);
    expect(probe.form.inputs).toBe(2); // props.fields = ["title", "owner"]
    expect(probe.form.labels).toBe(2); // each input has an associated <label> (a11y)
  });

  it('field: renders an accessible enum <select> with one option per choice', () => {
    expect(probe.field.hasSelect).toBe(true);
    expect(probe.field.hasLabel).toBe(true);
    expect(probe.field.options).toBe(3); // ["draft", "review", "published"]
  });

  it('badge: renders its declared text with role="status"', () => {
    expect(probe.badge.role).toBe('status');
    expect(probe.badge.text).toBe('In Review');
  });

  it('tree: recurses the bound nested nodes into role="treeitem" nodes with a nested group', () => {
    expect(probe.tree.hasTreeRole).toBe(true);
    expect(probe.tree.items).toBe(3); // 1 root + 2 children
    expect(probe.tree.nestedGroups).toBeGreaterThan(0); // recursion actually executed
    expect(probe.tree.expanded).toBeGreaterThan(0); // parent carries aria-expanded="true"
  });

  it('timeline: renders one entry per bound item', () => {
    expect(probe.timeline.hasOl).toBe(true);
    expect(probe.timeline.boundLen).toBe(2); // session.variants seeded two entries
    expect(probe.timeline.entries).toBe(2);
    expect(probe.timeline.whenLabels).toBe(2); // date/when inference rendered per entry
  });

  it('grid: renders a css-grid box wrapping its slotted children', () => {
    expect(probe.grid.hasGridBox).toBe(true);
    expect(probe.grid.style).toContain('repeat(2'); // columns:2 => 2-track grid
    expect(probe.grid.slottedChildren).toBe(2); // both <sf-text> cells slot in
  });

  it('container: renders a role="group" section wrapping its slotted child', () => {
    expect(probe.container.hasSection).toBe(true);
    expect(probe.container.slottedBadge).toBe(true); // the badge slots into the container
  });
});
