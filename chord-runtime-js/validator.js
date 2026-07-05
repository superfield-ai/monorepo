// chord-runtime-js/validator.js — dev-scout (#70) fabric-independent shared home
// for the deterministic, isomorphic spec validator (protocol §5).
//
// SEAM DECISION (chord/REFACTOR-PLAN.md, "shared-module home"): see
// chord-runtime-js/store.js for the full rationale. This is the STABLE IMPORT PATH
// chord-client-js/runtime.js and agent/consumer.ts use instead of importing
// `fabric/validator.js` directly. Today it is a thin re-export of the unmoved
// fabric/validator.js; #74 performs the actual relocation + repoints fabric/'s
// remaining importers.
export * from '../fabric/validator.js';
export { default } from '../fabric/validator.js';
