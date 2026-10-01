// chord-server-ts/src/index.ts
//
// The reference TypeScript Chord server. This is an ADDITIVE wrapper: it does NOT
// re-implement the session hub, the Session/authority core, the path-containment
// guard, or the WebSocket `/ws` boot. All of that already lives in the consolidated
// pure core under `server/` (server/hub.ts, server/session.ts, server/path-contain.ts)
// and is composed by `server/index.ts`'s `start()`. Recent refactors (#66/#69)
// deliberately collapsed the duplicated hub fan-out / traversal guards into that one
// boot; re-doing the WS/upgrade/makeClient wiring here would regress that work.
//
// So chord-server-ts adds only Chord-specific PACKAGING on top of the core boot:
//   - a Chord-appropriate default `projectDir` (the flagship Markdown editor),
//   - loading the normative capability registry `chord/capabilities.json` at boot and
//     advertising it on the Started result (an independent client can also just
//     `GET /chord/capabilities.json` — it is served under the `chord` static root),
//   - its own env-driven standalone bin (see ../bin/chord-server.ts).
//
// It reuses the pure core VERBATIM by importing `start` from `../../server/index`;
// nothing in `server/` is modified. The 366-test suite stays green.

import path from 'node:path';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';

import { start as coreStart, type StartOpts, type Started } from '../../server/index';

// From chord-server-ts/src/index.ts, `../..` is the repository root.
const REPO_ROOT = fileURLToPath(new URL('../..', import.meta.url));

// Chord's default active project (architecture §1.1): the flagship Markdown editor.
// Its tests/fixtures/ dir holds the a–e golden vectors' spec halves.
const DEFAULT_PROJECT_DIR = path.join(REPO_ROOT, 'examples', 'markdown-editor');

// The normative capability registry the server advertises (chord/capabilities.json).
// It is DESCRIPTIVE (it declares which authority a capability requires; it never
// grants authority — the hub/Session remains the sole authority boundary, C6). We
// load it here purely to advertise it and to loud-fail if the normative artifact is
// missing; enforcement stays in the pure core's OP_CAPABILITY / isAllowed path.
const CHORD_DIR = path.join(REPO_ROOT, 'chord');
const REGISTRY_PATH = path.join(CHORD_DIR, 'capabilities.json');

export interface CapabilityRegistry {
  registryVersion?: string;
  capabilities?: Array<Record<string, unknown>>;
  [k: string]: unknown;
}

// The Chord server's boot result: the core `Started` contract ({ url, port, host,
// hub, close }) plus the advertised registry it loaded at boot.
export interface ChordStarted extends Started {
  /** The normative capability registry parsed from chord/capabilities.json. */
  registry: CapabilityRegistry;
  /** Convenience: the registry's `registryVersion` (advertised version). */
  registryVersion: string | undefined;
}

/** Options for {@link startChordServer}: the core StartOpts, with Chord defaults. */
export type ChordStartOpts = StartOpts;

/**
 * Load the normative capability registry (chord/capabilities.json). Loud-fails if
 * the artifact is absent or unparseable — a missing normative registry must never be
 * silently tolerated (the server would advertise nothing to independent clients).
 */
export async function loadRegistry(): Promise<CapabilityRegistry> {
  const raw = await readFile(REGISTRY_PATH, 'utf8');
  return JSON.parse(raw) as CapabilityRegistry;
}

/**
 * Boot the reference Chord server.
 *
 * Delegates the entire transport (static serving of `chord-client-js`/`chord-runtime-js`/`chord`/`node_modules`
 * + `/fixtures`, the `/ws` WebSocket bridge to the authoritative `SessionHub`, and
 * the `{ url, port, host, hub, close }` contract) to the consolidated core `start()`.
 * On top of that it applies the Chord default `projectDir` and advertises the
 * normative capability registry.
 *
 * @param opts core StartOpts. `projectDir` defaults to the flagship Markdown editor;
 *   `port` 0 => ephemeral; `host` '0.0.0.0'/'::' is loopback-normalized in `url`.
 * @returns the core Started result extended with the advertised `registry`.
 */
export async function startChordServer(opts: ChordStartOpts = {}): Promise<ChordStarted> {
  // Load (and validate the presence of) the advertised registry before we listen,
  // so a broken normative artifact surfaces as a boot failure, not a 404 later.
  const registry = await loadRegistry();
  const started = await coreStart({ projectDir: DEFAULT_PROJECT_DIR, ...opts });
  return {
    ...started,
    registry,
    registryVersion: typeof registry.registryVersion === 'string' ? registry.registryVersion : undefined,
  };
}

// `start` is the name the conformance harness/tests expect (they swap ONLY the
// server import; see test/chord-server-ts-conformance.test.ts). It is an alias of
// startChordServer so both call sites resolve to the same Chord boot.
export const start = startChordServer;

export type { StartOpts, Started, StaticMount } from '../../server/index';
