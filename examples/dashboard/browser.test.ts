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