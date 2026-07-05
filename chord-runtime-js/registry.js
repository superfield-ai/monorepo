// chord-runtime-js/registry.js — dev-scout (#70) fabric-independent shared home
// for the bounded vocabulary whitelist (protocol §3.4, C3).
//
// SEAM DECISION (chord/REFACTOR-PLAN.md, "shared-module home"): see
// chord-runtime-js/store.js for the full rationale. This is the STABLE IMPORT PATH
// chord-client-js/runtime.js and agent/consumer.ts use instead of importing
// `fabric/registry.js` directly. Today it is a thin re-export of the unmoved
// fabric/registry.js (no default export to re-export); #74 performs the actual
// relocation + repoints fabric/'s remaining importers.
export * from '../fabric/registry.js';
