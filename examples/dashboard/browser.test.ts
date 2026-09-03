/**
 * End-to-end browser test for the dashboard, run against a real page.
 *
 *   bun test examples/dashboard/browser.test.ts
 *
 * Needs a running dashboard server (the test talks to DASHBOARD_URL, default
 * http://localhost:8787) and Playwright with browsers installed:
 *
 *   bun run examples/dashboard/server.ts        # shell 1
 *   bun test examples/dashboard/browser.test.ts # shell 2
 *
 * Playwright is resolved from PLAYWRIGHT_PATH, falling back to the hermes
 * agent install. Browsers live in ~/.cache/ms-playwright. The server being
 * down, or Playwright missing, is a hard failure — never a silent skip.
 */
import { expect, test, describe, beforeAll, afterAll } from "bun:test";

const BASE = process.env.DASHBOARD_URL ?? "http://localhost:8787";
const CLAIM = {
  kind: "held",
  holder: "e69133331ca94ca8b58149c924ea24c80c68c36aba64bcc9c008302c31c50ac3/test-worker",
  held: true,
  expired: false,
  reclaimable: false,
  secsHeld: 100,
  secsRemaining: 14000,
};

async function loadPlaywright() {
  const candidates = [
    process.env.PLAYWRIGHT_PATH,
    "/drive2/home/lucas/.hermes/hermes-agent/node_modules/playwright",
  ].filter(Boolean) as string[];
  for (const p of candidates) {
    try {
      return await import(p);
    } catch {}
  }
  throw new Error("playwright not found — set PLAYWRIGHT_PATH (browsers already in ~/.cache/ms-playwright)");
}

let browser: any = null;
let pageErrors: string[] = [];

beforeAll(async () => {
  let res: Response;
  try {
    res = await fetch(BASE, { signal: AbortSignal.timeout(5000) });
  } catch {
    throw new Error(
      `dashboard server not running at ${BASE} — start it with: bun run examples/dashboard/server.ts`,
    );
  }
  if (!res.ok) throw new Error(`dashboard server at ${BASE} answered ${res.status}`);
  // A server reachable at BASE is not necessarily *this* checkout's server —
  // a stray dashboard process left running from another worktree/repo (same
  // default port 8787) answers 200 too, just with a different public/*.js.
  // That silently replaces every DAG assertion below with a test of someone
  // else's code. Fail loudly and specifically instead.
  const html = await res.text();
  if (!html.includes("/dag-layout.js")) {
    throw new Error(
      `dashboard server at ${BASE} is not serving this checkout's public/index.html ` +
        `(missing the dag-layout.js script tag) — it's likely a stray server left running ` +
        `from a different worktree squatting on the same port. Kill it and start ` +
        `\`bun run examples/dashboard/server.ts\` from this checkout, or point DASHBOARD_URL ` +
        `at a fresh port.`,
    );
  }
  const { chromium } = await loadPlaywright();
  browser = await chromium.launch({ headless: true });
});

afterAll(async () => {
  if (browser) await browser.close();
});

async function openPage() {
  const page = await browser.newPage();
  pageErrors = [];
  page.on("pageerror", (err: any) => pageErrors.push(String(err?.message ?? err)));
  await page.goto(BASE, { waitUntil: "domcontentloaded" });
  // Bootstrap island + the first SSE frame arrive within a second or two;
  // networkidle is unusable here because the SSE stream never closes.
  await page.waitForTimeout(1200);
  return page;
}

describe("dashboard browser", () => {
  test("page loads without console errors", async () => {
    const page = await browser.newPage();
    pageErrors = [];
    page.on("pageerror", (err: any) => pageErrors.push(String(err?.message ?? err)));
    const errors: string[] = [];
    const warnings: string[] = [];
    page.on("console", (msg: any) => {
      if (msg.type() === "error") errors.push(msg.text());
      if (msg.type() === "warning") warnings.push(msg.text());
    });
    await page.goto(BASE, { waitUntil: "domcontentloaded" });
    // Bootstrap island + the first SSE frame arrive within a second or two;
    // networkidle is unusable here because the SSE stream never closes.
    await page.waitForTimeout(1200);

    expect(pageErrors).toEqual([]);
    // Whitelist here only if a run shows genuinely external noise (e.g. the
    // Google Fonts stylesheet being blocked by the network).
    expect(errors).toEqual([]);
    if (warnings.length) console.log("[browser.test] console warnings on live page:", warnings);

    const dom = await page.evaluate(() => ({
      ticks: document.querySelectorAll("#rail .tick").length,
      stats: document.getElementById("stats")?.textContent ?? "",
      icon: !!document.querySelector('link[rel="icon"]'),
    }));
    expect(dom.ticks).toBeGreaterThan(0);
    expect(dom.stats.length).toBeGreaterThan(0);
    expect(dom.icon).toBe(true);
    await page.close();
  });

  test("ungrouped in-progress features render blue ticks", async () => {
    const res = await fetch(`${BASE}/api/plan`);
    expect(res.ok).toBe(true);
    const snap = await res.json();

    const page = await openPage();
    const out = await page.evaluate(
      (baseSnap: any) => {
        const snap = JSON.parse(JSON.stringify(baseSnap));
        const ungrouped = Object.values(snap.features).filter(
          (f: any) => !f.group && !f.archived && !f.archivedAt,
        );
        let id: string;
        if (ungrouped.length) {
          id = (ungrouped[0] as any).id;
        } else {
          // No ungrouped feature in the live plan: fabricate one from a copy
          // so the overflow cluster still has something to render.
          const donor = Object.values(snap.features).find((f: any) => !f.archived && !f.archivedAt) as any;
          id = `browser-test-injected-${Date.now()}`;
          const f = JSON.parse(JSON.stringify(donor));
          f.id = id;
          f.group = null;
          f.deps = [];
          f.criteria = [];
          f.testPlan = [];
          f.status = "Proposed";
          f.kind = donor.kind ?? "Feature";
          f.risk = donor.risk ?? 3;
          f.problem = donor.problem ?? "injected by browser test";
          f.rank = null;
          f.ci = {
            ran: false, green: false, headSha: null, branchSha: null,
            stale: false, behind: false, review: "None", mergeable: false,
            draft: false, reviewSha: null, collected: 0, executed: 0,
            suites: 0, passed: 0, failed: 0, ignored: 0,
          };
          snap.features[id] = f;
        }
        const f = snap.features[id];
        f.claim = {
          kind: "held",
          holder: "e69133331ca94ca8b58149c924ea24c80c68c36aba64bcc9c008302c31c50ac3/test-worker",
          held: true,
          expired: false,
          reclaimable: false,
          secsHeld: 100,
          secsRemaining: 14000,
        };
        f.status = "InProgress";
        f.branchTime = Math.floor(Date.now() / 1000) - 20 * 60;
        snap.generatedAt = Date.now();

        (window as any).render(snap);

        const tick = document.querySelector<HTMLElement>(`#rail button.tick[title^="${id}"]`);
        const row = document.querySelector<HTMLElement>(`#groups .frow[data-id="${id}"]`);
        return {
          id,
          railClusters: [...document.querySelectorAll("#rail .cluster .cl")].map((e) => e.textContent),
          tick: tick
            ? { classes: tick.className, style: tick.getAttribute("style") ?? "" }
            : null,
          rowState: row ? row.getAttribute("data-state") : null,
          rowGly: row ? !!row.querySelector(".gly.st-prog") : false,
          activityPill: !!document.querySelector("#activity .actrow .pill.st-prog"),
        };
      },
      snap,
    );

    // The overflow cluster's label falls back to shortName("unassigned").
    expect(out.railClusters).toContain("unassigned");
    expect(out.tick).not.toBeNull();
    expect(out.tick!.classes).toContain("st-prog");
    expect(out.tick!.style).toContain("linear-gradient");
    expect(out.tick!.style).toContain("var(--s-prog)");
    // 20-minute-old branchTime must land the stuck marker (orange dot).
    expect(out.tick!.classes).toContain("stuck");
    expect(out.rowState).toBe("prog");
    expect(out.rowGly).toBe(true);
    expect(out.activityPill).toBe(true);
    expect(pageErrors).toEqual([]);
    await page.close();
  });

  test("regression: renderDag and downstream exist and DAG toggles", async () => {
    const page = await openPage();
    const api = await page.evaluate(() => ({
      renderDag: typeof (window as any).renderDag,
      downstream: typeof (window as any).downstream,
    }));
    expect(api.renderDag).toBe("function");
    expect(api.downstream).toBe("function");

    const featuresBtn = page.locator('#dag-toggle button[data-v="features"]');
    if (await featuresBtn.count()) {
      await featuresBtn.click();
      await page.waitForTimeout(200);
      const dagLen = await page.evaluate(() => document.getElementById("dag")?.innerHTML.length ?? 0);
      expect(dagLen).toBeGreaterThan(0);
      expect(pageErrors).toEqual([]);
      await page.locator('#dag-toggle button[data-v="groups"]').click();
      await page.waitForTimeout(200);
    }
    expect(pageErrors).toEqual([]);
    await page.close();
  });
});

/**
 * The group and feature dependency graphs used to place nodes from a
 * hand-maintained coordinate table (public/app.js's old `LAYOUT`/`EDGES`
 * consts) and route every edge as a fixed path. That worked for the ~14
 * groups it was tuned for, but with more groups (or any feature-level
 * fixture, which was never in the table at all) edges increasingly crossed
 * through unrelated node boxes, and every new group needed someone to
 * re-tune the table by hand to keep the picture legible.
 *
 * public/dag-layout.js replaces that with an algorithmic layered (Sugiyama-
 * style) layout: longest-path layering, dummy waypoints for edges spanning
 * more than one layer, and iterated barycenter ordering to cut down edge
 * crossings. These tests inject synthetic fixtures well past the old
 * table's 14-group ceiling — including edges that deliberately skip several
 * layers, the exact shape that used to cut through other nodes — and assert
 * geometrically, from the rendered SVG, that no node overlaps another node
 * and no edge segment crosses through the interior of any node's box.
 */
describe("layered DAG layout has no overlap", () => {
  type Box = { x1: number; y1: number; x2: number; y2: number };
  type Seg = [[number, number], [number, number]];

  function segmentsFromPath(d: string): Seg[] {
    const toks = d.trim().split(/\s+/);
    let cx = Number(toks[1]), cy = Number(toks[2]);
    const pts: [number, number][] = [[cx, cy]];
    let i = 3;
    while (i < toks.length) {
      const cmd = toks[i], v = Number(toks[i + 1]);
      if (cmd === "H") cx = v;
      else if (cmd === "V") cy = v;
      pts.push([cx, cy]);
      i += 2;
    }
    const segs: Seg[] = [];
    for (let k = 0; k < pts.length - 1; k++) segs.push([pts[k], pts[k + 1]]);
    return segs;
  }

  // Only the *interior* of a box counts — a segment's own endpoint is
  // expected to touch the box it connects to (that's the node it enters or
  // leaves), so a mere boundary touch is not an overlap.
  function segCrossesBoxInterior(seg: Seg, box: Box): boolean {
    const [[x1, y1], [x2, y2]] = seg;
    if (y1 === y2) {
      if (y1 <= box.y1 || y1 >= box.y2) return false;
      const lo = Math.min(x1, x2), hi = Math.max(x1, x2);
      return hi > box.x1 && lo < box.x2;
    }
    if (x1 <= box.x1 || x1 >= box.x2) return false;
    const lo = Math.min(y1, y2), hi = Math.max(y1, y2);
    return hi > box.y1 && lo < box.y2;
  }

  function boxesOverlap(a: Box, b: Box): boolean {
    const ox = Math.min(a.x2, b.x2) - Math.max(a.x1, b.x1);
    const oy = Math.min(a.y2, b.y2) - Math.max(a.y1, b.y1);
    return ox > 0 && oy > 0;
  }

  async function extractDag(page: any): Promise<{ rects: Box[]; paths: string[] }> {
    const raw = await page.evaluate(() => {
      const svg = document.getElementById("dag")!;
      const rects = [...svg.querySelectorAll("rect")].map((r) => ({
        x: Number(r.getAttribute("x")),
        y: Number(r.getAttribute("y")),
        w: Number(r.getAttribute("width")),
        h: Number(r.getAttribute("height")),
      }));
      const paths = [...svg.querySelectorAll("g[marker-end] > path")].map((p) => p.getAttribute("d") ?? "");
      return { rects, paths };
    });
    return { rects: raw.rects.map((r: any) => ({ x1: r.x, y1: r.y, x2: r.x + r.w, y2: r.y + r.h })), paths: raw.paths };
  }

  function assertNoOverlap(rects: Box[], paths: string[], label: string) {
    for (let i = 0; i < rects.length; i++) {
      for (let j = i + 1; j < rects.length; j++) {
        expect(boxesOverlap(rects[i], rects[j]), `${label}: node ${i} overlaps node ${j}`).toBe(false);
      }
    }
    for (const d of paths) {
      for (const seg of segmentsFromPath(d)) {
        for (const box of rects) {
          expect(segCrossesBoxInterior(seg, box), `${label}: an edge segment (${JSON.stringify(seg)}) crosses through a node box`).toBe(false);
        }
      }
    }
  }

  test("group DAG: dense multi-layer fixture has no node/edge overlap", async () => {
    const res = await fetch(`${BASE}/api/plan`);
    expect(res.ok).toBe(true);
    const base = await res.json();

    const page = await openPage();
    const ok = await page.evaluate((baseSnap: any) => {
      const snap = JSON.parse(JSON.stringify(baseSnap));
      const template = snap.groups[0];
      const mk = (id: string, deps: string[]) => ({
        ...template,
        id,
        name: `Synthetic ${id}`,
        goal: "",
        deps,
        kids: [],
        n: 0,
        done: 0,
        archived: false,
        archivedAt: null,
        blockedBy: [],
        state: "open",
      });

      // 28 synthetic groups: a 7-long spine, a dozen diamonds fanning off
      // it, a second wave feeding off those, and one edge spanning nearly
      // the whole graph — well past the old table's 14-group ceiling, and
      // shaped so several edges must skip multiple layers.
      const synth: any[] = [];
      synth.push(mk("s0", []));
      for (let i = 1; i <= 6; i++) synth.push(mk(`s${i}`, [`s${i - 1}`]));
      for (let i = 0; i < 12; i++) synth.push(mk(`d${i}`, [`s${i % 6}`, `s${(i + 2) % 6}`]));
      for (let i = 0; i < 8; i++) synth.push(mk(`f${i}`, [`d${i % 12}`, "s6"]));
      synth.push(mk("far", ["s0", "f0", "f7"]));

      snap.groups = synth;
      snap.generatedAt = Date.now();
      (window as any).render(snap);
      return true;
    }, base);
    expect(ok).toBe(true);

    const { rects, paths } = await extractDag(page);
    expect(rects.length).toBeGreaterThan(20);
    expect(paths.length).toBeGreaterThan(15);
    assertNoOverlap(rects, paths, "group DAG");
    expect(pageErrors).toEqual([]);
    await page.close();
  });

  test("feature DAG: dense multi-layer fixture has no node/edge overlap", async () => {
    const res = await fetch(`${BASE}/api/plan`);
    expect(res.ok).toBe(true);
    const base = await res.json();

    const page = await openPage();
    const ok = await page.evaluate((baseSnap: any) => {
      const snap = JSON.parse(JSON.stringify(baseSnap));
      const ids = Object.keys(snap.features);
      const template = snap.features[ids[0]];
      const mk = (id: string, deps: string[]) => ({
        ...template,
        id,
        deps,
        group: null,
        problem: `synthetic ${id}`,
        criteria: [],
        testPlan: [],
        status: "Proposed",
        rank: null,
      });

      // 8 layers of 6 features each, where a node depends on two nodes a
      // few layers back rather than always the one directly upstream — the
      // shape that forces edges to skip past unrelated nodes.
      const synth: Record<string, any> = {};
      const layers: string[][] = [];
      for (let l = 0; l < 8; l++) {
        const layer: string[] = [];
        for (let i = 0; i < 6; i++) {
          const id = `synth-l${l}-n${i}`;
          const deps: string[] = [];
          if (l > 0) {
            const back = layers[Math.max(0, l - 1 - (i % 3))];
            deps.push(back[i % back.length]);
            if (back.length > 1) deps.push(back[(i + 2) % back.length]);
          }
          synth[id] = mk(id, deps);
          layer.push(id);
        }
        layers.push(layer);
      }

      snap.features = synth;
      snap.generatedAt = Date.now();
      (document.querySelector('#dag-toggle button[data-v="features"]') as HTMLElement)?.click();
      (window as any).render(snap);
      return true;
    }, base);
    expect(ok).toBe(true);
    await page.waitForTimeout(100);

    const { rects, paths } = await extractDag(page);
    expect(rects.length).toBeGreaterThan(20);
    assertNoOverlap(rects, paths, "feature DAG");
    expect(pageErrors).toEqual([]);
    await page.close();
  });
});