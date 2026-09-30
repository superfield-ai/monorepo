// chord-runtime-js/compat.js — compatibility manifest check (C7, WP §4.1/§8.3).
//
// Relocated here (issue #74, retiring the Lit client's directory) as the
// framework-neutral shared home for chord-client-js/runtime.js (browser ESM) and
// agent/consumer.ts (Node) — see chord/REFACTOR-PLAN.md D7. Byte-identical semantics
// to the module this replaces (formerly this same filename under the retired
// directory).
//
// The runtime and the spec are two cached artifacts with different lifecycles.
// A spec declares the runtime major version it requires (`runtimeVersion`). If a
// spec asks for a runtime we are not, we must NOT crash or blank-box; we emit a
// `version-skew` diagnostic and let the runtime degrade (repair -> polymorphic
// fallback). Pure, no I/O, isomorphic.

// The single runtime major this build implements (matches schema enum ["1"]).
//
// dev-scout #31 seam (offline SW cache-versioning, #28 / C7): RUNTIME_VERSION is
// the source of truth for the Service-Worker runtime-cache name. RESOLVED decision
// (see examples/operator-console/SEAMS.md, mirrored on issue #28): #28 derives a
// versioned cache name `sf-runtime-v${RUNTIME_VERSION}` and purges stale
// `sf-runtime-*` caches on the SW `activate` event, rather than a `?v=` asset-URL
// query — the server serves static with `Cache-Control: no-cache`, so a query bust
// is unreliable and would rewrite chord-client-js/index.html asset URLs. checkCompat still
// runs on the served spec for spec-vs-runtime skew. No behaviour change here.
export const RUNTIME_VERSION = '1';

// Diagnostic = { kind:'version-skew', message, path }
export function checkCompat(spec, { runtimeVersion = RUNTIME_VERSION } = {}) {
  const out = [];
  if (!spec || typeof spec !== 'object') return out;
  const v = spec.runtimeVersion;
  // A missing/empty version is a schema concern (required), not a skew; let the
  // schema validator own that message so we do not double-report.
  if (v === undefined || v === null || v === '') return out;
  if (String(v) !== String(runtimeVersion)) {
    out.push({
      kind: 'version-skew',
      path: 'runtimeVersion',
      message: `spec.runtimeVersion "${v}" is not compatible with runtime "${runtimeVersion}"`,
    });
  }
  return out;
}

export function isCompatible(specVersion, runtimeVersion = RUNTIME_VERSION) {
  return String(specVersion) === String(runtimeVersion);
}
