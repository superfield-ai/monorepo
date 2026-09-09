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
      // Nested-mode boxes (rect.dag-box) are containers, not nodes — they
      // must never count as node rects for overlap purposes.
      const rects = [...svg.querySelectorAll("rect:not(.dag-box)")].map((r) => ({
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

  test("group DAG: nested groups re-lay out as clusters enclosing their children", async () => {
    const res = await fetch(`${BASE}/api/plan`);
    expect(res.ok).toBe(true);
    const base = await res.json();

    const page = await openPage();
    const out = await page.evaluate((baseSnap: any) => {
      const snap = JSON.parse(JSON.stringify(baseSnap));
      const template = snap.groups[0];
      const mk = (id: string, deps: string[], extra: any = {}) => ({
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
        groupKids: [],
        parent: null,
        ...extra,
      });

      // A phase-of-groups parent (the phase-flowd shape) with three flat
      // children, plus unrelated flat groups. f4 depends on the phase so an
      // edge routes to the phase's box even though nested mode draws no node
      // there. Same fixture as the flat-view tests, so the two layouts can
      // be compared for the re-arrangement.
      const synth: any[] = [
        mk("phase", [], { name: "Phase: synthetic", groupKids: ["g0", "g1", "g2"] }),
        mk("g0", [], { parent: "phase" }),
        mk("g1", ["g0"], { parent: "phase" }),
        mk("g2", ["g1"], { parent: "phase" }),
        mk("f1", [], {}),
        mk("f2", ["f1"], {}),
        mk("f3", ["f2"], {}),
        mk("f4", ["phase", "f3"], {}),
      ];

      snap.groups = synth;
      snap.generatedAt = Date.now();
      (window as any).render(snap);

      // The flat (toggle off) layout is the same deterministic call
      // renderGroupDag makes, so the test never hardcodes coordinates.
      const flatLayout = computeDagLayout(
        synth.map((g: any) => g.id),
        [
          { from: "g0", to: "g1" },
          { from: "g1", to: "g2" },
          { from: "f1", to: "f2" },
          { from: "f2", to: "f3" },
          { from: "phase", to: "f4" },
          { from: "f3", to: "f4" },
        ],
        { nodeWidth: 152, nodeHeight: 44, colGap: 46, rowGap: 14, originX: 20, originY: 40 },
      );
      const flatPos = (id: string) => flatLayout.positions.get(id);

      const svg = () => document.getElementById("dag")!;
      const rectBox = (r: Element) => ({
        x1: Number(r.getAttribute("x")),
        y1: Number(r.getAttribute("y")),
        x2: Number(r.getAttribute("x")) + Number(r.getAttribute("width")),
        y2: Number(r.getAttribute("y")) + Number(r.getAttribute("height")),
      });
      const nodeRects = () => [...svg().querySelectorAll("rect:not(.dag-box)")].map(rectBox);
      const boxRects = () => [...svg().querySelectorAll("rect.dag-box")].map(rectBox);
      const hasNodeAt = (rects: any[], p: any) => rects.some((r) => r.x1 === p.x && r.y1 === p.y);

      // Flat mode (the default): the phase is an ordinary node, no boxes.
      const flat = {
        nodes: nodeRects().length,
        boxes: boxRects().length,
        phaseNode: hasNodeAt(nodeRects(), flatPos("phase")),
      };

      // Nested mode on: the phase becomes a box around g0..g2, its node is
      // not drawn, and the graph re-lays out — the box is one compound node
      // of the main layout, so flat groups move to positions that leave room
      // for it (positions must differ from the flat layout, proving the
      // toggle re-arranges rather than overlays).
      (document.getElementById("nested-btn") as HTMLElement).click();
      const nested = {
        nodes: nodeRects().length,
        boxes: boxRects().length,
        phaseNode: hasNodeAt(nodeRects(), flatPos("phase")),
        text: svg().textContent ?? "",
      };
      const boxList = [...svg().querySelectorAll("rect.dag-box")].map((r) => ({
        nest: r.getAttribute("data-nest"),
        ...rectBox(r),
      }));
      const flatGroups = ["g0", "g1", "g2", "f1", "f2", "f3", "f4"];
      const moved = flatGroups.filter((id) => {
        const p = flatPos(id);
        return !nodeRects().some((r) => r.x1 === p.x && r.y1 === p.y);
      });
      const contains = (b: any, c: any) => b.x1 <= c.x1 && b.y1 <= c.y1 && b.x2 >= c.x2 && b.y2 >= c.y2;
      const phaseBox = boxList.find((b) => b.nest === "phase");
      // g0..g2 are the only groups inside the phase, so the box must enclose
      // exactly three node rects — and no outside rect may touch the box.
      const boxesOverlap = (a: any, b: any) =>
        Math.min(a.x2, b.x2) - Math.max(a.x1, b.x1) > 0 && Math.min(a.y2, b.y2) - Math.max(a.y1, b.y1) > 0;
      const nestedRects = nodeRects();
      const inside = phaseBox ? nestedRects.filter((r) => contains(phaseBox, r)) : [];
      const outsideTouching = phaseBox
        ? nestedRects.filter((r) => !inside.includes(r) && boxesOverlap(phaseBox, r))
        : [];

      return {
        flat,
        nested: {
          nodes: nested.nodes,
          boxes: nested.boxes,
          phaseNode: nested.phaseNode,
          fullNameShown: nested.text.includes("Phase: synthetic"),
          progressShown: nested.text.includes("0/3"),
        },
        moved,
        boxList,
        insideCount: inside.length,
        outsideTouching: outsideTouching.length,
      };
    }, base);

    // Flat mode: 8 ordinary nodes, no boxes, phase drawn as a node.
    expect(out.flat).toEqual({ nodes: 8, boxes: 0, phaseNode: true });
    // Nested mode: 7 nodes (phase skipped), one box, full name + completion.
    expect(out.nested).toMatchObject({
      nodes: 7,
      boxes: 1,
      phaseNode: false,
      fullNameShown: true,
      progressShown: true,
    });
    expect(out.boxList.map((b: any) => b.nest)).toEqual(["phase"]);
    // The re-layout proof: at least one flat group moved off its flat-mode
    // position, because the box is a compound node of the main layout.
    expect(out.moved.length).toBeGreaterThan(0);
    expect(out.moved).toContain("g0"); // children move into the box's interior
    // The box geometrically contains exactly its three children, and nothing
    // outside it overlaps it.
    expect(out.insideCount).toBe(3);
    expect(out.outsideTouching).toBe(0);
    expect(pageErrors).toEqual([]);

    // The node rects (boxes excluded by extractDag) are still overlap-free
    // while nested mode is on, and no edge crosses a node box — the engine's
    // guarantee survives the two-pass compound layout.
    const { rects, paths } = await extractDag(page);
    expect(rects.length).toBe(7);
    assertNoOverlap(rects, paths, "nested group DAG");
    expect(pageErrors).toEqual([]);

    // Toggling off restores the flat rendering: box gone, parent node back.
    const off = await page.evaluate(() => {
      (document.getElementById("nested-btn") as HTMLElement).click();
      const layout = computeDagLayout(
        ["phase", "g0", "g1", "g2", "f1", "f2", "f3", "f4"],
        [
          { from: "g0", to: "g1" },
          { from: "g1", to: "g2" },
          { from: "f1", to: "f2" },
          { from: "f2", to: "f3" },
          { from: "phase", to: "f4" },
          { from: "f3", to: "f4" },
        ],
        { nodeWidth: 152, nodeHeight: 44, colGap: 46, rowGap: 14, originX: 20, originY: 40 },
      );
      const p = layout.positions.get("phase");
      const rectBox = (r: Element) => ({
        x1: Number(r.getAttribute("x")),
        y1: Number(r.getAttribute("y")),
        x2: Number(r.getAttribute("x")) + Number(r.getAttribute("width")),
        y2: Number(r.getAttribute("y")) + Number(r.getAttribute("height")),
      });
      const nodeRects = [...document.getElementById("dag")!.querySelectorAll("rect:not(.dag-box)")].map(rectBox);
      return {
        nodes: nodeRects.length,
        boxes: document.querySelectorAll("rect.dag-box").length,
        phaseNode: nodeRects.some((r) => r.x1 === p.x && r.y1 === p.y),
      };
    });
    expect(off).toEqual({ nodes: 8, boxes: 0, phaseNode: true });
    expect(pageErrors).toEqual([]);
    await page.close();
  });

  test("feature DAG: nested boxes gather a group's drawn features", async () => {
    const res = await fetch(`${BASE}/api/plan`);
    expect(res.ok).toBe(true);
    const base = await res.json();

    const page = await openPage();
    const out = await page.evaluate((baseSnap: any) => {
      const snap = JSON.parse(JSON.stringify(baseSnap));
      const ids = Object.keys(snap.features);
      const template = snap.features[ids[0]];
      const mk = (id: string, deps: string[], group: string | null) => ({
        ...template,
        id,
        deps,
        group,
        problem: `synthetic ${id}`,
        criteria: [],
        testPlan: [],
        status: "Proposed",
        rank: null,
      });

      // Three groups with dependency chains (so every feature is drawn), one
      // group with a single drawn feature (no box — a lone feature needs no
      // container), and an ungrouped pair (stays unboxed).
      snap.features = {
        a1: mk("a1", [], "gA"),
        a2: mk("a2", ["a1"], "gA"),
        a3: mk("a3", ["a2"], "gA"),
        b1: mk("b1", [], "gB"),
        b2: mk("b2", ["b1"], "gB"),
        s1: mk("s1", [], "gSolo"),
        u1: mk("u1", [], null),
        u2: mk("u2", ["u1"], null),
      };
      snap.groups = [
        { ...snap.groups[0], id: "gA", name: "Group Alpha", kids: [], n: 0, done: 0 },
        { ...snap.groups[0], id: "gB", name: "Group Beta", kids: [], n: 0, done: 0 },
        { ...snap.groups[0], id: "gSolo", name: "Group Solo", kids: [], n: 0, done: 0 },
      ];
      snap.generatedAt = Date.now();

      // Switch to the features view with the view buttons, render the
      // fixture, then toggle nested — the toggle handler re-renders the
      // current view itself, which is exactly the path being tested.
      (document.querySelector('#dag-toggle button[data-v="features"]') as HTMLElement)?.click();
      (window as any).render(snap);
      (document.getElementById("nested-btn") as HTMLElement).click();

      const svg = () => document.getElementById("dag")!;
      const rectBox = (r: Element) => ({
        x1: Number(r.getAttribute("x")),
        y1: Number(r.getAttribute("y")),
        x2: Number(r.getAttribute("x")) + Number(r.getAttribute("width")),
        y2: Number(r.getAttribute("y")) + Number(r.getAttribute("height")),
      });
      const nodeRects = () => [...svg().querySelectorAll("rect:not(.dag-box)")].map(rectBox);
      const boxRects = () => [...svg().querySelectorAll("rect.dag-box")].map(rectBox);
      const boxes = [...svg().querySelectorAll("rect.dag-box")].map((r) => ({
        nest: r.getAttribute("data-nest"),
        label: (r.nextElementSibling?.textContent ?? "").trim(),
        ...rectBox(r),
      }));

      // Expected feature positions come from the same deterministic layout
      // call renderFeatureDag makes, so the test never hardcodes coordinates.
      const featLayout = computeDagLayout(
        ["a1", "a2", "a3", "b1", "b2", "u1", "u2"],
        [
          { from: "a1", to: "a2" },
          { from: "a2", to: "a3" },
          { from: "b1", to: "b2" },
          { from: "u1", to: "u2" },
        ],
        {
          nodeWidth: 250, nodeHeight: 26, colGap: 40, rowGap: 8, originX: 20, originY: 56,
          initialCompare: (a: string, b: string) =>
            (snap.features[a]?.group ?? "").localeCompare(snap.features[b]?.group ?? "") || a.localeCompare(b),
        },
      );
      const rectOf = (id: string) => {
        const p = featLayout.positions.get(id);
        return { x1: p.x, y1: p.y, x2: p.x + 250, y2: p.y + 26 };
      };
      const contains = (b: any, c: any) => b.x1 <= c.x1 && b.y1 <= c.y1 && b.x2 >= c.x2 && b.y2 >= c.y2;
      const boxOf = (nest: string) => boxes.find((b) => b.nest === nest);
      const ownInside = (nest: string, ids: string[]) =>
        ids.every((id) => contains(boxOf(nest)!, rectOf(id)));

      const nested = {
        boxes: boxes.length,
        nests: boxes.map((b) => b.nest),
        labels: boxes.map((b) => b.label),
        aInside: ownInside("gA", ["a1", "a2", "a3"]),
        bInside: ownInside("gB", ["b1", "b2"]),
      };

      // Toggle off: boxes gone, all seven drawn features remain.
      (document.getElementById("nested-btn") as HTMLElement).click();
      const flat = { boxes: boxRects().length, nodes: nodeRects().length };

      return { nested, flat, allNodes: nodeRects().length };
    }, base);

    // s1 is isolated (no deps, nothing depends on it) so it is not drawn:
    // 7 drawn features, not 8.
    expect(out.allNodes).toBe(7);
    // Nested on: one box per group with ≥2 drawn features — gA and gB only
    // (gSolo has a single drawn feature; the ungrouped pair gets no box) —
    // each labelled with the group's full name and containing its own
    // features' rects.
    expect(out.nested).toMatchObject({
      boxes: 2,
      nests: ["gA", "gB"],
      labels: ["Group Alpha", "Group Beta"],
      aInside: true,
      bInside: true,
    });
    // Nested off: no boxes.
    expect(out.flat).toEqual({ boxes: 0, nodes: 7 });
    expect(pageErrors).toEqual([]);
    await page.close();
  });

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