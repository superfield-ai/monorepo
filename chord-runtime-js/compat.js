// chord-runtime-js/compat.js — dev-scout (#70) fabric-independent shared home for
// the runtime/spec compatibility check (C7, WP §4.1/§8.3).
//
// SEAM DECISION (chord/REFACTOR-PLAN.md, "shared-module home"): see
// chord-runtime-js/store.js for the full rationale. This is the STABLE IMPORT PATH
// chord-client-js/runtime.js and agent/consumer.ts use instead of importing
// `fabric/compat.js` directly. Today it is a thin re-export of the unmoved
// fabric/compat.js (no default export to re-export); #74 performs the actual
// relocation + repoints fabric/'s remaining importers.
export * from '../fabric/compat.js';
