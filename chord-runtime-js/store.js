// chord-runtime-js/store.js — dev-scout (#70) fabric-independent shared home for
// the framework-neutral in-browser/Node shared-state client (protocol §8, C6, C11).
//
// SEAM DECISION (chord/REFACTOR-PLAN.md, "shared-module home"): chord-client-js/
// runtime.js (browser ESM) and agent/consumer.ts (Node) both need `Store` without
// depending on the `fabric/` name — `fabric/` is scheduled for retirement (#74).
// This module is the STABLE IMPORT PATH those two consumers use from now on.
//
// Today it is a thin, byte-identical-semantics re-export: the real implementation
// still lives at fabric/store.js (untouched) because #74 owns the actual file move
// plus repointing fabric/'s REMAINING importers (studio/*, testkit/gates.ts, the
// store/consumer-seam tests). When #74 lands, the real module moves here and
// fabric/store.js becomes the re-export shim (direction reversed) — this path does
// not change for either consumer either way.
export * from '../fabric/store.js';
export { default } from '../fabric/store.js';
