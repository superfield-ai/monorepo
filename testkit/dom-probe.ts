// testkit/dom-probe.ts — the ONE shadow-DOM-piercing traversal shared by every
// in-page probe across the fabric-testing library (testkit/journeys.ts) and the
// example scenarios (examples/**/tests/journeys.ts).
//
// WHY this file exists: the deep query that pierces OPEN shadow roots is the
// load-bearing seam for ALL DOM evidence (Lit primitives render `<sf-*>` custom
// elements whose entry <button>s live in shadow DOM). It used to be copy-pasted
// into every in-page probe function (4× in testkit/journeys.ts + a 5th in the
// operator-console example), so a traversal fix needed 5 synchronised edits. Now
// it is defined ONCE here and injected into every serialized probe.
//
// SERIALIZATION CONTRACT: probe functions are shipped into the page by
// `actor.eval(fn)` (Playwright `page.evaluate`), which serializes `fn` via
// `fn.toString()`. A serialized function therefore CANNOT close over module-scope
// helpers — the closure is lost. `inPage(body)` solves this by textually prepending
// the traversal's SOURCE (derived from the real `deepQueryAll` below, so there is a
// single source of truth) into a fresh function whose body re-parses `body` with
// `deepQueryAll` in lexical scope. The composed function's `.toString()` carries the
// full source, so Playwright injects the helper alongside the probe body.

/**
 * Deep query across OPEN shadow roots. Returns every element matching `selector`
 * reachable from `root` (default `document`), descending into each element's
 * `shadowRoot` and piercing `root`'s OWN shadow root too (so passing an
 * `<sf-*>` host as `root` still finds the entries inside its shadow DOM).
 *
 * Runs BOTH in the page (injected via `inPage`) and in Node (jsdom/unit tests) —
 * it references only `document`/`Set`/`Array`, all available in either context.
 */
export function deepQueryAll(selector: string, root?: any): any[] {
  root = root || (globalThis as any).document;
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

// Single source of truth for the injected traversal: the function's own source.
// `inPage` prepends this so every serialized probe shares ONE implementation.
export const DEEP_QUERY_ALL_SRC = deepQueryAll.toString();

/**
 * Wrap an in-page probe `body` so the shared `deepQueryAll` traversal is in scope
 * when Playwright injects it into the page. Returns a serializable function with
 * the same single-argument calling convention as `actor.eval(fn, arg)`.
 *
 * Usage:
 *   const inPageProbe = inPage(function (arg) { ... deepQueryAll('sf-' + name) ... });
 *   await actor.eval(inPageProbe, { surfaceName: 'outline' });
 *
 * `deepQueryAll` is `declare`d (ambient) in the caller module so TypeScript accepts
 * the reference; at runtime it resolves to the injected source, NOT the module import.
 */
export function inPage<T = any>(body: (arg?: any) => T): (arg?: any) => T {
  // `new Function(...).toString()` preserves the full composed body, so Playwright
  // serializes the traversal source together with the probe body.
  return new Function(
    'arg',
    `const deepQueryAll = ${DEEP_QUERY_ALL_SRC};\nreturn (${body.toString()})(arg);`,
  ) as (arg?: any) => T;
}

export default { deepQueryAll, DEEP_QUERY_ALL_SRC, inPage };
