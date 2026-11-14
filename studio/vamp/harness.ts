// vamp/harness.ts — long-lived headless-browser harness (architecture §1.2, PART B).
//
// A long-lived Playwright/Chromium instance that hosts many application variants
// at once. Each ACTOR is its own browser CONTEXT (true isolation, WP §6.2), but
// every actor in a run points at the SAME server session, so shared state flows
// A<->B (this is what makes Agent A's nav surface appear for Agent B). The harness
// only DRIVES and OBSERVES the real runtime through real user-style actions and
// the server wire protocol — it never bypasses validation, roles, or the design
// system. It is imported by the eval layer as a module, not a network API.
//
// Constraints touched (self-verified below): C8 (executed-assertion grading —
// eval()/click()/press()/waitFor() + capture produce the executed evidence the
// vamp gates require), C9 (capture surfaces validator diagnostics so degrade→fallback is
// observable, never a silent blank box), C6 (openActor passes `role` to the server
// via the page URL; the harness never widens authority — the server stays the
// boundary), C11 (deterministic seed served by the server; no per-actor network).
//
// ----------------------------------------------------------------------------
// Runtime seams this harness depends on (published by the client's runtime on `window`):
//
//   window.__SF_STORE__        the in-browser shared-state client instance.
//                              MUST expose a spec-op sender; the harness calls the
//                              first of these that exists, in order:
//                                sendSpecOp(spec) | injectSpec(spec) |
//                                sendSpec(spec)   | send(spec)
//                              The sender pushes a `{t:"spec-op", session, spec}`
//                              frame to the server (protocol §8.1) so the server
//                              broadcasts a fresh state to ALL actors and the
//                              runtime re-mounts cleanly (not an in-place patch).
//
//   window.__SF_RENDER_EPOCH__ (optional) a number incremented on every (re)mount.
//                              If present, injectSpec()/openActor() use it to wait
//                              for a confirmed clean re-mount. If absent, the
//                              harness falls back to a network-idle settle.
//
//   window.__SF_DIAGNOSTICS__  the runtime's structured diagnostics array
//                              (read by capture.ts; protocol §6).
// ----------------------------------------------------------------------------

import { chromium } from 'playwright';
import type { Browser, BrowserContext, Page } from 'playwright';
import { capture, type Capture, type ConsoleEntry } from './capture';

// The domain spec is untrusted dynamic JSON — typed loosely (protocol §3).
type Spec = Record<string, any>;

/** Pinned viewport for deterministic screenshots (overridable via launch opts). */
export const DEFAULT_VIEWPORT = { width: 1280, height: 800 };

/** Default per-action timeout (ms) for navigation / waits. */
export const DEFAULT_TIMEOUT = 15000;

const STORE_GLOBAL = '__SF_STORE__';
const EPOCH_GLOBAL = '__SF_RENDER_EPOCH__';

/** Identity of an actor's session join, derived from the page URL params. */
interface ActorDescriptor {
  session: string;
  actor: string;
  role: string;
  url: string;
}

interface ActorArgs {
  context: BrowserContext;
  page: Page;
  /** live console/error buffer (wired before load) */
  consoleLog: ConsoleEntry[];
  descriptor: ActorDescriptor;
  timeout: number;
}

/**
 * One actor = one isolated browser context + page, joined to a server session.
 * Created via `Harness.openActor`; do not construct directly.
 */
export class Actor {
  context: BrowserContext;
  page: Page;
  consoleLog: ConsoleEntry[];
  id: string;
  actor: string;
  session: string;
  role: string;
  url: string;
  private _timeout: number;

  constructor({ context, page, consoleLog, descriptor, timeout }: ActorArgs) {
    this.context = context;
    this.page = page;
    this.consoleLog = consoleLog;
    this.id = descriptor.actor;
    this.actor = descriptor.actor;
    this.session = descriptor.session;
    this.role = descriptor.role;
    this.url = descriptor.url;
    this._timeout = timeout;
  }

  /**
   * Push a spec change as a `spec-op` THROUGH the page's store, so it travels via
   * the server and is broadcast to every actor in the session (protocol §8.1). This
   * is a clean re-mount path, never an in-place patch. Resolves once the re-mount
   * is confirmed (render epoch advanced) or, if the runtime doesn't expose an
   * epoch, after the network settles.
   *
   * @param spec  a FULL domain spec (protocol §8.1 spec-op payload)
   */
  async injectSpec(spec: Spec): Promise<this> {
    const hasEpoch = await this.eval(
      (g) => typeof (window as any)[g] === 'number',
      EPOCH_GLOBAL,
    );
    const before = hasEpoch
      ? await this.eval((g) => (window as any)[g], EPOCH_GLOBAL)
      : 0;

    await this.eval(
      ({ g, spec }) => {
        const store = (window as any)[g];
        if (!store) {
          throw new Error(`[harness] runtime store window.${g} is not available`);
        }
        const send =
          store.sendSpecOp || store.injectSpec || store.sendSpec || store.send;
        if (typeof send !== 'function') {
          throw new Error(
            `[harness] window.${g} exposes no spec-op sender ` +
              `(expected sendSpecOp/injectSpec/sendSpec/send)`,
          );
        }
        // page.evaluate awaits a returned promise, so async senders are handled.
        return send.call(store, spec);
      },
      { g: STORE_GLOBAL, spec },
    );

    if (hasEpoch) {
      await this.waitFor(
        ({ g, before }) => (window as any)[g] > before,
        { g: EPOCH_GLOBAL, before },
      );
    } else {
      await this.page.waitForLoadState('networkidle').catch(() => {});
    }
    return this;
  }

  /**
   * Structured capture: { screenshot:Buffer, axTree, dom, console:[], diagnostics:[] }.
   */
  capture(): Promise<Capture> {
    return capture(this.page, this.consoleLog);
  }

  /**
   * Run `fn` in the page and return its JSON-serializable result. Mirrors
   * Playwright's `page.evaluate` arg passing (the function is injected over CDP,
   * so it is not subject to page CSP / the no-eval rule): with 0 or 1 trailing
   * arg `fn` receives that value; with >1 it receives them as an array.
   */
  eval<T>(fn: (arg: any) => T, ...args: any[]): Promise<T> {
    return this.page.evaluate(fn, args.length > 1 ? args : args[0]);
  }

  /**
   * Click a selector as a user would (focuses, then clicks).
   */
  async click(selector: string): Promise<this> {
    await this.page.click(selector, { timeout: this._timeout });
    return this;
  }

  /**
   * Press a key on the focused element (e.g. 'Enter', 'Space', 'Tab') — used to
   * prove keyboard-operability of generated surfaces (PRD §10 / a11y).
   */
  async press(key: string): Promise<this> {
    await this.page.keyboard.press(key);
    return this;
  }

  /**
   * Wait until `predicateFn` returns truthy in the page. Same arg semantics as
   * `eval`. Throws on timeout.
   */
  async waitFor(predicateFn: (arg: any) => any, ...args: any[]): Promise<this> {
    await this.page.waitForFunction(
      predicateFn,
      args.length > 1 ? args : args[0],
      { timeout: this._timeout },
    );
    return this;
  }

  /** Drop just this actor/variant (WP §6.2: closing a context is cheap). */
  async close(): Promise<void> {
    await this.context.close();
  }
}

interface HarnessArgs {
  browser: Browser;
  baseUrl: string;
  viewport: { width: number; height: number };
  timeout: number;
  clientPath: string;
}

interface LaunchOpts {
  baseUrl: string;
  headless?: boolean;
  viewport?: { width: number; height: number };
  timeout?: number;
  /**
   * The client app path an actor's page loads, appended to `baseUrl` before the
   * `?session&actor&role` query. Defaults to `'/chord-client-js/index.html'` — the
   * Phase-4 Alpine reference client (the retiring Lit client was removed in #74).
   * Downstream (journeys, deriveSemanticObservation, runConformance) is
   * client-agnostic: it drives the runtime purely through
   * window.__SF_STORE__ / __SF_RENDER_EPOCH__.
   */
  clientPath?: string;
}

// ----------------------------------------------------------------------------
// Per-actor option-bag seam (dev-scout #31 — "Product proof surfaces" phase).
//
// `openActor` accepts an ADDITIVE bag of per-actor option slots so the phase's
// three sibling features extend the harness along DISJOINT axes in parallel,
// without touching each other's slot and without changing behaviour for any
// existing caller. Each slot's default reproduces the pre-seam context exactly.
//
//   • viewport        — #27 (mobile-surface conformance, C12). A per-actor
//                       viewport override; when omitted it falls back to the
//                       harness-level viewport, so single-viewport callers are
//                       byte-identical. #27 opens one actor at a desktop and
//                       one at a mobile (<=720px) viewport to drive
//                       chord-client-js/runtime.js pickSurface (see docs/protocol.md
//                       §10, C12; docs/prd.md one-description-many-surfaces).
//
//   • serviceWorkers  — #28 (offline read via Service Worker cache, C11). The
//                       Playwright context's Service-Worker handling. Undefined
//                       => Playwright default ('allow'), i.e. unchanged. #28
//                       toggles this and drives the offline reload with the
//                       actor's own `context.setOffline(true)` (already exposed
//                       on Actor.context); the scout only reserves the disjoint
//                       slot. See docs/architecture.md §2 (caching row: app-shell
//                       via Service Worker + Cache API) and C11.
//
// The two slots are DISJOINT: #27 never sets `serviceWorkers`, #28 never sets
// `viewport`, so the features cannot collide on this seam. Canonical decision
// record: examples/operator-console/SEAMS.md.
// ----------------------------------------------------------------------------

/** Additive, disjoint per-actor option slots for `openActor` (see block above). */
export interface ActorOptionSlots {
  /** #27 slot — per-actor viewport override; defaults to the harness viewport. */
  viewport?: { width: number; height: number };
  /**
   * #28 slot — Service-Worker handling for this actor's browser context.
   * `undefined` => Playwright's default ('allow'), preserving current behaviour.
   */
  serviceWorkers?: 'allow' | 'block';
}

/**
 * Build the Playwright `newContext` options for one actor from the harness-level
 * defaults plus the additive per-actor option slots (dev-scout #31 seam). Pure and
 * side-effect free so the additive/backward-compatible contract is unit-testable
 * without a real browser.
 *
 * DEFAULTS ARE BYTE-IDENTICAL to the pre-seam context literal: with no slots the
 * returned object equals `{ viewport: <harness viewport>, deviceScaleFactor: 1,
 * colorScheme: 'light', reducedMotion: 'reduce' }` and carries no `serviceWorkers`
 * key (so Playwright's default applies).
 */
export function buildContextOptions(
  harnessViewport: { width: number; height: number },
  slots: ActorOptionSlots = {},
): Record<string, any> {
  const opts: Record<string, any> = {
    // #27 slot (disjoint): per-actor override, else the harness viewport.
    viewport: slots.viewport ?? harnessViewport,
    deviceScaleFactor: 1,
    colorScheme: 'light',
    reducedMotion: 'reduce', // disable animations for deterministic capture
  };
  // #28 slot (disjoint): only set when explicitly requested, so an unset slot
  // leaves the context byte-identical to the pre-seam behaviour.
  if (slots.serviceWorkers !== undefined) opts.serviceWorkers = slots.serviceWorkers;
  return opts;
}

/**
 * The long-lived headless browser. One instance per eval run; many actors.
 * Construct via `Harness.launch`.
 */
export class Harness {
  browser: Browser;
  baseUrl: string;
  viewport: { width: number; height: number };
  timeout: number;
  clientPath: string;
  actors: Actor[];

  constructor({ browser, baseUrl, viewport, timeout, clientPath }: HarnessArgs) {
    this.browser = browser;
    // Normalise: strip a single trailing slash so URL joining is predictable.
    this.baseUrl = baseUrl.replace(/\/+$/, '');
    this.viewport = viewport;
    this.timeout = timeout;
    this.clientPath = clientPath;
    this.actors = [];
  }

  /**
   * Launch a long-lived headless Chromium (architecture §1.2).
   * @param opts.baseUrl                 e.g. "http://localhost:8080"
   */
  static async launch({
    baseUrl,
    headless = true,
    viewport = DEFAULT_VIEWPORT,
    timeout = DEFAULT_TIMEOUT,
    clientPath = '/chord-client-js/index.html',
  }: LaunchOpts = {} as LaunchOpts): Promise<Harness> {
    if (!baseUrl) throw new Error('[harness] Harness.launch requires { baseUrl }');
    const browser = await chromium.launch({
      headless,
      args: [
        // Deterministic rendering for fair screenshot comparison (WP §6.2).
        '--force-color-profile=srgb',
        '--hide-scrollbars',
        '--font-render-hinting=none',
        '--disable-lcd-text',
      ],
    });
    return new Harness({ browser, baseUrl, viewport, timeout, clientPath });
  }

  /**
   * Open a new actor: a fresh browser CONTEXT (true isolation) whose page loads
   * `${baseUrl}${clientPath}?session&actor&role`. Both actors in a run use
   * the SAME `session`, so server-broadcast state flows between them. `role` is
   * passed to the server (which enforces it — C6); the harness never widens it.
   *
   * Resolves once the runtime store is present and the first mount is confirmed.
   *
   * @param args.actor    actor id (e.g. "A" / "B")
   * @param args.role     e.g. "editor" / "viewer"
   * @param args.seed     optional version-of-record fixture to seed a fresh session
   *                      from (the join `seed`, protocol §8.1). Omitted => 'baseline'.
   * @param args.token    optional per-session token that keeps a privileged role from
   *                      being downgraded to `watch` on a tokened session (§10).
   * @param args.viewport (#27 slot) optional per-actor viewport override; defaults to
   *                      the harness-level viewport (single-viewport callers unchanged).
   * @param args.serviceWorkers (#28 slot) optional Service-Worker handling for this
   *                      actor's context; omitted => Playwright default ('allow').
   *                      See the ActorOptionSlots block above.
   */
  async openActor({
    session,
    actor,
    role,
    seed,
    token,
    vouch,
    viewport,
    serviceWorkers,
  }: {
    session: string;
    actor: string;
    role: string;
    seed?: string;
    token?: string;
    // The one-time vouch secret (studio agent). Carried in the URL fragment, never the query.
    vouch?: string;
  } & ActorOptionSlots): Promise<Actor> {
    if (!session || !actor || !role) {
      throw new Error('[harness] openActor requires { session, actor, role }');
    }

    // Additive per-actor option-bag seam (#31): disjoint #27 viewport / #28
    // serviceWorkers slots. Defaults reproduce the pre-seam context exactly.
    const context = await this.browser.newContext(
      buildContextOptions(this.viewport, { viewport, serviceWorkers }),
    );

    // Wire console/error capture BEFORE navigation so first-load errors are caught.
    const consoleLog: ConsoleEntry[] = [];
    const page = await context.newPage();
    page.on('console', (msg) => {
      consoleLog.push({
        type: msg.type(),
        text: msg.text(),
        location: msg.location(),
      });
    });
    page.on('pageerror', (err) => {
      consoleLog.push({
        type: 'error',
        text: err && err.message ? err.message : String(err),
        location: { url: page.url() },
      });
    });

    const params = new URLSearchParams({ session, actor, role });
    // Optional join `seed` / `token` (protocol §8.1/§8.3). Appended only when supplied so
    // the default actor URL is unchanged; the runtime reads them and the store forwards
    // them on the join frame.
    if (seed) params.set('seed', seed);
    // `token` / `vouch` are secrets: they ride the URL FRAGMENT (never sent to the server, never in a query).
    const secrets = new URLSearchParams();
    if (token) secrets.set('token', token);
    if (vouch) secrets.set('vouch', vouch);
    const fragment = secrets.toString();
    const url = `${this.baseUrl}${this.clientPath}?${params.toString()}${fragment ? `#${fragment}` : ''}`;

    await page.goto(url, { waitUntil: 'domcontentloaded', timeout: this.timeout });

    // Wait for the shared-state client to be published (store connected + joined).
    await page.waitForFunction((g) => !!(window as any)[g], STORE_GLOBAL, {
      timeout: this.timeout,
    });

    // Wait for the first confirmed mount if the runtime exposes a render epoch;
    // otherwise this resolves immediately (epoch is optional).
    await page
      .waitForFunction(
        (g) => {
          const e = (window as any)[g];
          return typeof e === 'number' ? e >= 1 : true;
        },
        EPOCH_GLOBAL,
        { timeout: this.timeout },
      )
      .catch(() => {});

    // The descriptor never carries the fragment secrets.
    const descriptor: ActorDescriptor = { session, actor, role, url: url.split('#')[0] };
    const a = new Actor({
      context,
      page,
      consoleLog,
      descriptor,
      timeout: this.timeout,
    });
    this.actors.push(a);
    return a;
  }

  /** Tear down the browser and every actor/context. */
  async close(): Promise<void> {
    this.actors = [];
    await this.browser.close();
  }
}

export default Harness;
