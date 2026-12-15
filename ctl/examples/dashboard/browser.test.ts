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
    await page.route("https://fonts.googleapis.com/**", (route: any) => route.fulfill({ contentType: "text/css", body: "" }));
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
            stale: false, behind: false, mergeable: false,
            draft: false, collected: 0, executed: 0,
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
        (window as any).showTab("features");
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

  test("dependency graph: open work only, dropdown highlights one group", async () => {
    const res = await fetch(`${BASE}/api/plan`);
    expect(res.ok).toBe(true);
    const base = await res.json();
    const page = await openPage();
    expect(await page.locator("#dag-toggle").count()).toBe(0);

    const out = await page.evaluate((baseSnap: any) => {
      const snap = JSON.parse(JSON.stringify(baseSnap));
      const template = snap.features[Object.keys(snap.features)[0]];
      const mk = (id: string, deps: string[], group: string, status: string) => ({
        ...template, id, deps, group, status, archived: false, archivedAt: null,
        claimed: null, criteria: ["c"], testPlan: ["t"], ready: false, rank: null,
      });
      snap.features = {
        a1: mk("a1", [], "gA", "Specced"),
        a2: mk("a2", ["a1"], "gA", "Specced"),
        b1: mk("b1", ["a1"], "gB", "Specced"),
        old: mk("old", [], "gA", "Merged"),
        b2: mk("b2", ["old", "b1"], "gB", "Specced"),
        lone: mk("lone", [], "gC", "Specced"),
      };
      const g = snap.groups[0];
      snap.groups = [
        { ...g, id: "gA", name: "Group A", kids: ["a1", "a2", "old"], n: 3, done: 1, deps: [] },
        { ...g, id: "gB", name: "Group B", kids: ["b1", "b2"], n: 2, done: 0, deps: [] },
        { ...g, id: "gC", name: "Group C", kids: ["lone"], n: 1, done: 0, deps: [] },
      ];
      snap.generatedAt = Date.now();
      (window as any).render(snap);
      const sel = document.getElementById("dag-group") as HTMLSelectElement;
      const drawn = () => document.querySelectorAll("#dag g > g").length;
      const before = { options: [...sel.options].map((o) => o.value), nodes: document.querySelectorAll("#dag rect").length };
      sel.value = "gB";
      sel.dispatchEvent(new Event("change"));
      const hl = document.querySelectorAll("#dag .dag-hl").length;
      const dim = document.querySelectorAll("#dag .dag-dim").length;
      sel.value = "gC";
      sel.dispatchEvent(new Event("change"));
      const loneHl = document.querySelectorAll("#dag .dag-hl").length;
      sel.value = "";
      sel.dispatchEvent(new Event("change"));
      return { before, hl, dim, loneHl, hlAfter: document.querySelectorAll("#dag .dag-hl").length, drawn: drawn() };
    }, base);

    // The merged feature is not drawn: four open nodes, each with a pill.
    expect(out.before.options).toEqual(["", "gA", "gB", "gC"]);
    expect(out.hl).toBe(2);
    // Every open feature is drawn: picking gB dims a1, a2 and the independent lone.
    expect(out.dim).toBe(3);
    // A group whose only open feature has no dependency edge is drawn too.
    expect(out.loneHl).toBe(1);
    expect(out.hlAfter).toBe(0);
    expect(pageErrors).toEqual([]);
    await page.close();
  });

  test("dependency graph: independent open work is drawn, no open work hides the SVG", async () => {
    const res = await fetch(`${BASE}/api/plan`);
    const base = await res.json();
    const page = await openPage();
    const out = await page.evaluate((baseSnap: any) => {
      const snap = JSON.parse(JSON.stringify(baseSnap));
      const template = snap.features[Object.keys(snap.features)[0]];
      const mk = (id: string, deps: string[], status: string) => ({
        ...template, id, deps, group: "gA", status, archived: false, archivedAt: null,
        claimed: null, criteria: ["c"], testPlan: ["t"], ready: false, rank: null,
      });
      const g = snap.groups[0];
      snap.groups = [{ ...g, id: "gA", name: "Group A", kids: ["x", "y"], n: 2, done: 0, deps: [] }];
      const svg = document.getElementById("dag")!;
      const cap = document.getElementById("dag-caption")!;
      // Two open features whose only dependency is merged: no open edge, both drawn.
      snap.features = { m: mk("m", [], "Merged"), x: mk("x", ["m"], "Specced"), y: mk("y", ["m"], "InProgress") };
      snap.generatedAt = Date.now();
      (window as any).render(snap);
      const indep = { hidden: svg.hasAttribute("hidden"), nodes: [...svg.querySelectorAll("g > g title")].map((t) => t.textContent!.split(" ")[0]).sort() };
      // Everything done: nothing to draw.
      snap.features = { m: mk("m", [], "Merged") };
      snap.generatedAt = Date.now() + 1;
      (window as any).render(snap);
      const empty = { hidden: svg.hasAttribute("hidden"), text: svg.textContent, shown: svg.getBoundingClientRect().height, caption: cap.textContent };
      // One edge: the SVG comes back at its natural width, not stretched.
      snap.features = { x: mk("x", [], "Specced"), y: mk("y", ["x"], "Specced") };
      snap.generatedAt = Date.now() + 2;
      (window as any).render(snap);
      const vbW = Number(svg.getAttribute("viewBox")!.split(" ")[2]);
      return { indep, empty, back: { hidden: svg.hasAttribute("hidden"), w: svg.getBoundingClientRect().width, vbW } };
    }, base);

    expect(out.indep.hidden).toBe(false);
    expect(out.indep.nodes).toEqual(["x", "y"]);
    expect(out.empty.hidden).toBe(true);
    expect(out.empty.text).toBe("");
    expect(out.empty.shown).toBe(0);
    expect(out.empty.caption).toContain("No open features");
    expect(out.back.hidden).toBe(false);
    expect(out.back.w).toBeLessThanOrEqual(out.back.vbW + 0.5);
    expect(pageErrors).toEqual([]);
    await page.close();
  });

  test("CI is fetched only when selected and pages on demand", async () => {
    const page = await browser.newPage();
    const pages: string[] = [];
    await page.route("**/api/section?*", async (route: any) => {
      const params = new URL(route.request().url()).searchParams;
      expect(params.get("view")).toBe("ci");
      const requested = params.get("page") ?? "0";
      pages.push(requested);
      const index = Number(requested);
      const ids = Array.from({ length: 25 }, (_, i) => "run" + String(24 - i).padStart(2, "0"));
      await route.fulfill({ json: {
        page: index, pages: 3, pageSize: 10, ciFailures: [],
        ciSummary: { command: "checks", branches: 25, runs: 25, green: 25, red: 0, stale: 0, neverRun: 0, passed: 25, failed: 0, suites: 25 },
        runs: ids.slice(index * 10, (index + 1) * 10).map((id) => ({
          id, ci: { ran: true, green: true, stale: false, headSha: "abcdef0", passed: 1, failed: 0, suites: 1 },
        })),
      } });
    });
    await page.goto(BASE, { waitUntil: "domcontentloaded" });
    expect(pages).toEqual([]);
    await page.getByRole("button", { name: "CI", exact: true }).click();
    await page.getByText("run24", { exact: true }).waitFor();
    expect(await page.locator("#ci-jobs .fid").count()).toBe(10);
    await page.locator("#ci-next").click();
    await page.getByText("run14", { exact: true }).waitFor();
    expect(await page.locator("#ci-jobs .fid").count()).toBe(10);
    await page.locator("#ci-next").click();
    await page.getByText("run04", { exact: true }).waitFor();
    expect(await page.locator("#ci-jobs .fid").allTextContents()).toEqual(["run04", "run03", "run02", "run01", "run00"]);
    expect(await page.locator("#ci-next").isDisabled()).toBe(true);
    expect(await page.locator("#ci-page-info").textContent()).toContain("21–25 of 25");
    await page.getByRole("button", { name: "Overview", exact: true }).click();
    expect(await page.locator("#stats").isVisible()).toBe(true);
    await page.getByRole("button", { name: "CI", exact: true }).click();
    await page.getByText("run04", { exact: true }).waitFor();
    expect(pages).toEqual(["0", "1", "2"]);
    await page.close();
  });

  test("the overview omits specs and details load on click", async () => {
    const plan = await fetch(BASE + "/api/plan").then((response) => response.json());
    const feature = Object.values(plan.features).find((f: any) => !f.archived) as any;
    expect(feature).toBeDefined();
    expect(feature).not.toHaveProperty("criteria");
    expect(feature).not.toHaveProperty("testPlan");
    expect(feature).not.toHaveProperty("handoff");
    expect(plan).not.toHaveProperty("ciFailures");
    const page = await browser.newPage();
    const calls: string[] = [];
    page.on("request", (req: any) => {
      const url = new URL(req.url());
      if (url.pathname === "/api/feature") calls.push(url.searchParams.get("id") ?? "");
    });
    await page.goto(BASE, { waitUntil: "domcontentloaded" });
    expect(calls).toEqual([]);
    await page.evaluate((id: string) => (window as any).openDetail(id), feature.id);
    await page.locator("#detail-body .problem").waitFor();
    await page.waitForTimeout(5500);
    expect(calls).toEqual([feature.id]);
    await page.close();
  }, 15_000);

  test("completed groups load the archive index and selected month on demand", async () => {
    const page = await browser.newPage();
    const requests: (string | null)[] = [];
    await page.route("**/api/section?*", async (route: any) => {
      const params = new URL(route.request().url()).searchParams;
      const month = params.get("month");
      expect(params.get("view")).toBe("history");
      requests.push(month);
      await route.fulfill({ json: month ? { groups: [], features: {} } : { months: ["2026-12", "2026-11"] } });
    });
    await page.goto(BASE, { waitUntil: "domcontentloaded" });
    await page.getByRole("button", { name: "Features", exact: true }).click();
    expect(requests).toEqual([]);
    await page.getByRole("button", { name: "Completed groups", exact: true }).click();
    const month = page.locator("#history-month");
    await month.waitFor();
    expect(await month.inputValue()).toBe("2026-12");
    await month.selectOption("2026-11");
    await page.waitForFunction(() => document.getElementById("history-status")?.textContent === "");
    expect(requests).toEqual([null, "2026-12", "2026-11"]);
    await page.close();
  });

  test("an unchanged overview returns a bodyless 304", async () => {
    const response = await fetch(BASE + "/api/plan");
    const etag = response.headers.get("etag");
    expect(etag).toBeTruthy();
    const unchanged = await fetch(BASE + "/api/plan", { headers: { "if-none-match": etag! } });
    expect(unchanged.status).toBe(304);
    expect(await unchanged.text()).toBe("");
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
      // Nested-mode boxes (rect.dag-box) are containers, not nodes — they
      // must never count as node rects for overlap purposes.
      const rects = [...svg.querySelectorAll("rect:not(.dag-box):not(.dag-pill)")].map((r) => ({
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

  test("dag-layout: per-node sizes keep wide and narrow nodes apart", async () => {
    const page = await openPage();
    const out = await page.evaluate(() => {
      const sizes = new Map<string, { w: number; h: number }>([
        ["wide0", { w: 320, h: 80 }],
        ["narrow0", { w: 60, h: 30 }],
        ["wide1", { w: 320, h: 80 }],
        ["narrow1", { w: 60, h: 30 }],
      ]);
      const layout = computeDagLayout(
        ["wide0", "narrow0", "wide1", "narrow1"],
        [
          { from: "wide0", to: "narrow1" },
          { from: "narrow0", to: "wide1" },
        ],
        { nodeSizes: sizes, nodeWidth: 152, nodeHeight: 44, colGap: 46, rowGap: 14, originX: 20, originY: 40 },
      );
      const rects: any[] = [];
      for (const [id, s] of sizes) {
        const p = layout.positions.get(id);
        rects.push({ x1: p.x, y1: p.y, x2: p.x + s.w, y2: p.y + s.h });
      }
      return {
        rects,
        paths: [layout.edgePath("wide0", "narrow1"), layout.edgePath("narrow0", "wide1")],
        // Column 1 must start after the widest occupant of column 0 plus the
        // gap — the vertical leg of every edge routes inside that gap.
        col1X: layout.positions.get("narrow1").x,
        wide0Right: layout.positions.get("wide0").x + 320,
      };
    });

    // A 320-wide node in layer 0 pushes layer 1 out by (320 − 152) + 46 —
    // the gap the vertical edge legs travel in.
    expect(out.col1X).toBe(out.wide0Right + 46);
    assertNoOverlap(out.rects, out.paths.filter(Boolean), "per-node sizes");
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
        archived: false,
        archivedAt: null,
        claimed: null,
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