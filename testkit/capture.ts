// testkit/capture.ts — structured per-actor capture (protocol §6, supports C8/C9).
//
// capture() turns one rendered page into machine-gradable evidence. It is the
// observation half of the harness: eval/click/press DRIVE the app, capture()
// RECORDS what happened so the eval layer can assert on it (executed evidence,
// not appearance — C8). It also surfaces the runtime's structured diagnostics so
// a validate→repair→fallback degrade path is observable, never a silent blank box
// (C9 / C3 placeholder evidence).
//
// Determinism: no network is issued here. The screenshot is taken at the pinned
// viewport/colour-scheme configured by the context in harness.ts; callers should
// rely on the server's deterministic seed data, not per-capture fetches.

import type { Page } from 'playwright';

/** One entry in the live console/error buffer wired in harness.ts before load. */
export interface ConsoleEntry {
  type: string;
  text: string;
  location?: unknown;
}

/** Structured evidence captured from one rendered page (protocol §6). */
export interface Capture {
  screenshot: Buffer;
  axTree: object | null;
  dom: string;
  console: ConsoleEntry[];
  diagnostics: object[];
}

/**
 * Window seam the runtime publishes its diagnostics under (protocol §6.2).
 * The runtime MUST set `window.__SF_DIAGNOSTICS__` to the array of validator
 * Diagnostics ({ kind, message, path }) plus any captured runtime errors.
 */
export const DIAGNOSTICS_GLOBAL = '__SF_DIAGNOSTICS__';

/**
 * Capture structured evidence from a live page.
 *
 * @param page  the actor's page
 * @param consoleLog
 *        the live console buffer attached at context creation (in harness.ts).
 *        Passed in (not read from the page) so console errors emitted during the
 *        very first load are included — the listener is wired before navigation.
 */
export async function capture(page: Page, consoleLog: ConsoleEntry[] = []): Promise<Capture> {
  // Screenshot: PNG Buffer at the context's pinned viewport (set in harness.ts).
  // Not fullPage, so the pinned viewport defines the frame deterministically.
  const screenshot = await page.screenshot({ type: 'png', fullPage: false });

  // Accessibility tree: the on-design / a11y heuristics consume this (PRD §10).
  // interestingOnly:false so the full role/label structure is available to grade
  // keyboard-operability of generated surfaces (e.g. the outline).
  let axTree: object | null = null;
  try {
    // `page.accessibility` is deprecated and no longer on Playwright's public
    // Page type (>=1.55), but the namespace still exists at runtime. Reach it
    // through a runtime cast so the a11y snapshot keeps flowing to the graders.
    const a11y = (page as any).accessibility as
      | { snapshot(opts?: { interestingOnly?: boolean }): Promise<object | null> }
      | undefined;
    axTree = a11y ? await a11y.snapshot({ interestingOnly: false }) : null;
  } catch {
    axTree = null;
  }

  // DOM: full outerHTML structural snapshot (light DOM). Journeys assert on the
  // presence/shape of mounted primitives (e.g. an <sf-NAME> primitive after a spec-op).
  const dom = await page.evaluate(() => document.documentElement.outerHTML);

  // Runtime diagnostics: read from the window seam. Normalised to an array so a
  // missing/!array value never throws — absence of the seam yields [] (the
  // runtime simply published nothing yet), which the gates treat as "no
  // diagnostics", while real validator output flows through verbatim.
  const diagnostics = await page.evaluate((g) => {
    const d = (window as any)[g];
    if (Array.isArray(d)) return d;
    if (d == null) return [];
    return [d];
  }, DIAGNOSTICS_GLOBAL);

  // Snapshot (copy) the console buffer so later messages don't mutate this capture.
  return { screenshot, axTree, dom, console: consoleLog.slice(), diagnostics };
}
