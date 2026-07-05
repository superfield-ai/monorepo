// chord-server-ts/index.ts
//
// Public entry surface for the reference Chord server. Re-exports the composed boot
// from ./src/index so consumers can import either `chord-server-ts` (this file) or
// `chord-server-ts/src/index`. It adds no logic of its own — the boot is composed
// from the pure core in ./src/index (which imports `start` from ../server/index).

export {
  start,
  startChordServer,
  loadRegistry,
  type ChordStarted,
  type ChordStartOpts,
  type CapabilityRegistry,
} from './src/index';

export type { StartOpts, Started, StaticMount } from './src/index';
