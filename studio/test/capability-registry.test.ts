// test/capability-registry.test.ts — the normative capability registry (§7)
// AND the single-source-of-truth drift guards for the framework's other
// hand-mirrored normative vocabularies (issue #61).
//
// Offline, no browser, no server. Proves chord-runtime-js/capabilities.json is the
// machine-checkable capability registry docs/protocol.md §7 promises, and that every
// place capability knowledge lives in the repo is provably consistent with that one
// artifact:
//   - chord-runtime-js/registry.js CAPABILITIES (the isomorphic mirror the validator consumes),
//   - studio/server-ext.ts GATED_CAPABILITIES + INTENT_CAPABILITY (token gating + the
//     intent-capability matrix),
//   - server/session.ts OP_CAPABILITY (wire op -> required capability).
//
// It ALSO guards the three other normative vocabularies that were hand-copied
// across 2-4 shared artifacts with no drift test (issue #61 — asymmetric with the
// capability registry that #20 already guarded):
//   - the component/primitive enum: chord-runtime-js/registry.js COMPONENTS keys vs
//     chord-runtime-js/schema.json $defs.componentName.enum,
//   - the banned control-flow keys: chord-client-js/runtime.js repair() BANNED vs
//     chord-runtime-js/schema.json $defs.safeKey.not.enum vs $defs.node.not.anyOf,
//   - the runtime major version: chord-runtime-js/compat.js RUNTIME_VERSION vs
//     chord-runtime-js/schema.json properties.runtimeVersion.enum,
//   - the runtime capability IMPLEMENTATIONS: chord-client-js/runtime.js CAPABILITIES keys
//     vs the non-studio registered tokens (a registered non-studio capability that
//     the runtime cannot dispatch would render 'unknown-capability' at runtime).
//
// Why parse JS source text for runtime.js: chord-client-js/runtime.js imports
// ./primitives.js (custom elements / DOM) and is NOT import-free/no-DOM, so it
// cannot be imported into this node/offline suite the way registry.js and
// compat.js (both isomorphic) can. Following the same #20 pattern — keep the
// canonical literal where the import-free/no-DOM contract requires it, and make
// divergence RED with an executed set-equality test — the runtime.js literals are
// read from disk with plain parsers. compat.js and registry.js ARE isomorphic, so
// their canonical values are imported directly. (Before #74 retired the Lit client's
// directory, this same guard read the Lit runtime module — the reference client's
// runtime.js now carries the identical BANNED/CAPABILITIES structures asserted below.)
//
// Loud-skip: there is no skip path. Every artifact is read from disk (plain
// JSON.parse / plain source parse) or imported; if any is missing or malformed the
// test FAILS (not skips). Runs under SF_LLM_PROVIDER=off in the single required CI
// `test` job.
import { describe, it, expect, beforeAll } from 'vitest';
import { readFile } from 'node:fs/promises';

import * as registry from '../chord-runtime-js/registry.js';
import { RUNTIME_VERSION } from '../chord-runtime-js/compat.js';
import { GATED_CAPABILITIES, INTENT_CAPABILITY } from '../studio/server-ext';
import { OP_CAPABILITY } from '../server/session';

// Set-equality helper — exported semantics used by BOTH the real drift assertions
// and the negative meta-assertions that prove each guard is load-bearing (a mutated
// copy must be reported unequal, not silently equal).
function setsEqual<T>(a: Iterable<T>, b: Iterable<T>): boolean {
  const sa = new Set(a);
  const sb = new Set(b);
  if (sa.size !== sb.size) return false;
  for (const x of sa) if (!sb.has(x)) return false;
  return true;
}

// The capability token pattern the schema enforces (chord-runtime-js/schema.json $defs.capability).
const CAPABILITY_PATTERN = /^[a-z][a-zA-Z0-9]*\.[a-z][a-zA-Z0-9]*$/;

interface CapabilityEntry {
  token: string;
  effect: string;
  requiredAuthority: string;
  privileged: boolean;
}

let artifact: any;
let entries: CapabilityEntry[];
let tokens: string[];

beforeAll(async () => {
  // Plain JSON.parse loadability — exactly what an independent client in any
  // language does after GET /chord-runtime-js/capabilities.json.
  const raw = (await readFile(new URL('../chord-runtime-js/capabilities.json', import.meta.url))).toString();
  artifact = JSON.parse(raw);
  entries = artifact.capabilities as CapabilityEntry[];
  tokens = entries.map((e) => e.token);
});

describe('chord-runtime-js/capabilities.json — shape', () => {
  it('parses with plain JSON.parse into a versioned registry with a capabilities array', () => {
    expect(typeof artifact).toBe('object');
    expect(artifact.registryVersion).toBe('1');
    expect(Array.isArray(artifact.capabilities)).toBe(true);
    expect(artifact.capabilities.length).toBeGreaterThan(0);
  });

  it('every entry carries a schema-valid token, a non-empty effect, a required-authority declaration, and a boolean privileged flag', () => {
    for (const e of entries) {
      expect(typeof e.token).toBe('string');
      expect(e.token).toMatch(CAPABILITY_PATTERN);
      expect(typeof e.effect).toBe('string');
      expect(e.effect.trim().length).toBeGreaterThan(0);
      expect(typeof e.requiredAuthority).toBe('string');
      expect(e.requiredAuthority.trim().length).toBeGreaterThan(0);
      expect(typeof e.privileged).toBe('boolean');
    }
  });

  it('has no duplicate tokens', () => {
    expect(new Set(tokens).size).toBe(tokens.length);
  });
});

describe('chord-runtime-js/capabilities.json — sync with chord-runtime-js/registry.js CAPABILITIES', () => {
  it('the token set is EXACTLY equal to registry CAPABILITIES (no extra, no missing)', () => {
    // Set-equality — the scout-recorded drift guard (issue #29 seam). registry.js keeps
    // CAPABILITIES a literal Set to stay import-free/isomorphic; this test is what makes
    // divergence from the normative artifact RED, in lieu of a runtime JSON import.
    const registrySet = registry.CAPABILITIES as Set<string>;
    expect(new Set(tokens)).toEqual(registrySet);
    // and the predicate the validator actually calls agrees for every token.
    for (const t of tokens) expect(registry.hasCapability(t)).toBe(true);
  });
});

describe('chord-runtime-js/capabilities.json — consistency with the server capability surfaces', () => {
  const registered = (t: string) => tokens.includes(t);

  it('every GATED_CAPABILITIES token is a registered entry', () => {
    for (const cap of GATED_CAPABILITIES) expect(registered(cap)).toBe(true);
  });

  it('every INTENT_CAPABILITY token is a registered entry', () => {
    for (const cap of Object.values(INTENT_CAPABILITY)) expect(registered(cap)).toBe(true);
  });

  it('every OP_CAPABILITY token is a registered entry', () => {
    for (const cap of Object.values(OP_CAPABILITY)) expect(registered(cap)).toBe(true);
  });

  it("each entry's privileged flag agrees with GATED_CAPABILITIES membership", () => {
    const gated = new Set(GATED_CAPABILITIES);
    for (const e of entries) {
      expect(e.privileged).toBe(gated.has(e.token));
    }
    // and every gated capability is marked privileged (both directions).
    for (const cap of GATED_CAPABILITIES) {
      const entry = entries.find((e) => e.token === cap);
      expect(entry).toBeTruthy();
      expect(entry!.privileged).toBe(true);
    }
  });
});

// ---------------------------------------------------------------------------
// Issue #61 — single-source-of-truth drift guards for the OTHER normative
// vocabularies. Each guard is a set-equality assertion over the artifacts that
// hand-mirror one vocabulary, plus a negative meta-assertion that a deliberately
// mutated copy is reported UNEQUAL (proving the guard is load-bearing, not
// trivially green).
// ---------------------------------------------------------------------------

// The shared artifacts, read as raw text/JSON with plain parsers (no runtime import
// for the non-isomorphic runtime.js — see the header note).
let schemaJson: any;
let runtimeSrc: string;

// runtime.js repair() BANNED — the local control-flow blacklist the self-heal
// applies. Extracted from source text because runtime.js is not import-free/no-DOM.
function extractRuntimeBanned(src: string): string[] {
  const m = src.match(/const BANNED = new Set\(\[([\s\S]*?)\]\)/);
  if (!m) throw new Error('runtime.js: could not locate the BANNED Set literal');
  return [...m[1].matchAll(/'([^']+)'/g)].map((x) => x[1]);
}

// runtime.js CAPABILITIES — the named capability IMPLEMENTATIONS (the only place
// capability behaviour lives). Extracted keys of the module-level object literal.
function extractRuntimeCapabilityImpls(src: string): string[] {
  const m = src.match(/const CAPABILITIES = \{([\s\S]*?)\n\};/);
  if (!m) throw new Error('runtime.js: could not locate the CAPABILITIES object literal');
  return [...m[1].matchAll(/^\s*'([a-z][\w.]*)':\s*\(/gm)].map((x) => x[1]);
}

beforeAll(async () => {
  schemaJson = JSON.parse(
    (await readFile(new URL('../chord-runtime-js/schema.json', import.meta.url))).toString(),
  );
  runtimeSrc = (await readFile(new URL('../chord-client-js/runtime.js', import.meta.url))).toString();
});

describe('#61 — component/primitive enum: registry.js COMPONENTS == schema.json componentName.enum', () => {
  it('the two vocabularies are set-equal (no extra, no missing component)', () => {
    const registryNames = registry.COMPONENT_NAMES as string[];
    const schemaEnum = schemaJson.$defs.componentName.enum as string[];
    expect(registryNames.length).toBeGreaterThan(0);
    expect(schemaEnum.length).toBeGreaterThan(0);
    expect(setsEqual(registryNames, schemaEnum)).toBe(true);
    // and directly, so a mismatch prints the offending set diff.
    expect(new Set(registryNames)).toEqual(new Set(schemaEnum));
    // every registry component resolves to a tag (the runtime relies on this).
    for (const name of registryNames) expect(typeof registry.tagFor(name)).toBe('string');
  });

  it('is load-bearing: a mutated component enum is reported UNEQUAL', () => {
    const schemaEnum = schemaJson.$defs.componentName.enum as string[];
    expect(setsEqual(registry.COMPONENT_NAMES as string[], [...schemaEnum, 'sf-not-a-real-component'])).toBe(false);
    expect(setsEqual(registry.COMPONENT_NAMES as string[], schemaEnum.slice(1))).toBe(false);
  });
});

describe('#61 — banned control-flow keys: runtime.js BANNED == schema safeKey.not.enum == node.not.anyOf', () => {
  it('all three copies of the banned-key list are set-equal', () => {
    const runtimeBanned = extractRuntimeBanned(runtimeSrc);
    const safeKeyEnum = schemaJson.$defs.safeKey.not.enum as string[];
    const nodeAnyOf = (schemaJson.$defs.node.not.anyOf as Array<{ required: string[] }>).map(
      (b) => b.required[0],
    );
    expect(runtimeBanned.length).toBeGreaterThan(0);
    expect(safeKeyEnum.length).toBeGreaterThan(0);
    expect(nodeAnyOf.length).toBeGreaterThan(0);

    // pairwise set-equality across all three artifacts.
    expect(new Set(runtimeBanned)).toEqual(new Set(safeKeyEnum));
    expect(new Set(safeKeyEnum)).toEqual(new Set(nodeAnyOf));
    expect(new Set(nodeAnyOf)).toEqual(new Set(runtimeBanned));

    // every node.not.anyOf clause is a single { required: [key] } — the shape the
    // schema uses to forbid a control-flow key as an object member.
    for (const clause of schemaJson.$defs.node.not.anyOf as Array<{ required: string[] }>) {
      expect(Array.isArray(clause.required)).toBe(true);
      expect(clause.required.length).toBe(1);
    }
  });

  it('is load-bearing: mutating any one copy is reported UNEQUAL', () => {
    const runtimeBanned = extractRuntimeBanned(runtimeSrc);
    const safeKeyEnum = schemaJson.$defs.safeKey.not.enum as string[];
    // drop one key from a copy -> unequal.
    expect(setsEqual(runtimeBanned, safeKeyEnum.slice(1))).toBe(false);
    // add a stray key to a copy -> unequal.
    expect(setsEqual([...runtimeBanned, 'unless'], safeKeyEnum)).toBe(false);
  });
});

describe('#61 — runtime version: compat.js RUNTIME_VERSION consistent with schema runtimeVersion.enum', () => {
  it('RUNTIME_VERSION is exactly the single value the schema enum accepts', () => {
    const versionEnum = schemaJson.properties.runtimeVersion.enum as string[];
    expect(Array.isArray(versionEnum)).toBe(true);
    expect(versionEnum).toContain(RUNTIME_VERSION);
    // The schema enum is the single-value set {RUNTIME_VERSION}. This is what SUBSUMES
    // the standalone version-skew path in compat.checkCompat: every schema-valid spec
    // carries runtimeVersion === RUNTIME_VERSION, so checkCompat can only ever emit a
    // 'version-skew' diagnostic for a spec the schema already rejected. Guarding the
    // enum == {RUNTIME_VERSION} here keeps that subsumption true; if a future runtime
    // bump widens the enum without updating RUNTIME_VERSION (or vice versa) this goes RED.
    expect(new Set(versionEnum)).toEqual(new Set([RUNTIME_VERSION]));
  });

  it('is load-bearing: a version enum that omits RUNTIME_VERSION is reported UNEQUAL', () => {
    expect(setsEqual([`${RUNTIME_VERSION}-drift`], [RUNTIME_VERSION])).toBe(false);
  });
});

describe('#61 — runtime capability implementations cover every non-studio registered token', () => {
  // A registered token whose behaviour the studio tooling interprets (studio.*) is
  // deliberately NOT implemented in the framework runtime (see registry.js header:
  // studio.steer/studio.publish are interpreted by studio/server-ext.ts, never by the
  // runtime). Every OTHER registered capability MUST have a runtime implementation, or
  // dispatching it renders 'unknown-capability' at runtime with no CI signal.
  const nonStudio = (t: string) => !t.startsWith('studio.');

  it('runtime.js CAPABILITIES keys == the non-studio registered tokens (set-equal)', () => {
    const implemented = extractRuntimeCapabilityImpls(runtimeSrc);
    const registeredNonStudio = [...(registry.CAPABILITIES as Set<string>)].filter(nonStudio);
    expect(implemented.length).toBeGreaterThan(0);
    expect(registeredNonStudio.length).toBeGreaterThan(0);
    expect(new Set(implemented)).toEqual(new Set(registeredNonStudio));
    // every implemented token is itself a registered capability (no orphan impl).
    for (const t of implemented) expect(registry.hasCapability(t)).toBe(true);
    // and the studio.* tokens are registered but intentionally UNimplemented at runtime.
    const studioTokens = [...(registry.CAPABILITIES as Set<string>)].filter((t) => !nonStudio(t));
    for (const t of studioTokens) expect(implemented).not.toContain(t);
  });

  it('is load-bearing: dropping a non-studio impl is reported UNEQUAL', () => {
    const implemented = extractRuntimeCapabilityImpls(runtimeSrc);
    const registeredNonStudio = [...(registry.CAPABILITIES as Set<string>)].filter(nonStudio);
    // simulate forgetting to implement a newly-registered non-studio capability.
    expect(setsEqual(implemented, [...registeredNonStudio, 'entity.delete'])).toBe(false);
    // simulate an orphan runtime impl with no registered token.
    expect(setsEqual([...implemented, 'entity.delete'], registeredNonStudio)).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// #61 (extended by #76, updated by #74) — chord/ vs chord-runtime-js/
// normative-artifact drift guard.
//
// The Chord/Vamp refactor promotes chord/schema.json + chord/capabilities.json to
// the normative homes (D1) and repoints the RUNTIME consumers at them — the
// validator gate (vamp/gates.ts reads ../chord/schema.json), the runtime clients
// (chord-client-js/runtime.js fetches /chord/schema.json), and the server core (serves
// GET /chord/*.json). But the #61
// single-source-of-truth guards above cross-check registry.js/compat.js against the
// chord-runtime-js/ copies (relocated from fabric/ by #74, which retired the Lit
// client). Without this guard a registry change would keep chord-runtime-js/*.json in
// sync (guard-forced) while chord/*.json silently went stale — and the runtime would
// then enforce a STALE schema/registry with no CI signal. This asserts the two copies
// are byte-identical, so the #61 guards transitively cover the chord/ copies the
// runtime actually consumes. Same pattern: a real equality assertion plus a
// load-bearing negative meta-assertion.
// ---------------------------------------------------------------------------
// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: one copy of the contract: once chord-runtime-js/schema.json
// and capabilities.json are generated from or linked to chord/, this byte-equality suite is replaced by a check that
// they are produced from chord/ (or deleted with the copies).
describe('#76 — chord/ normative artifacts are byte-identical to their chord-runtime-js/ source', () => {
  let runtimeSchema: string;
  let chordSchema: string;
  let runtimeCaps: string;
  let chordCaps: string;

  beforeAll(async () => {
    runtimeSchema = (await readFile(new URL('../chord-runtime-js/schema.json', import.meta.url))).toString();
    chordSchema = (await readFile(new URL('../chord/schema.json', import.meta.url))).toString();
    runtimeCaps = (await readFile(new URL('../chord-runtime-js/capabilities.json', import.meta.url))).toString();
    chordCaps = (await readFile(new URL('../chord/capabilities.json', import.meta.url))).toString();
  });

  it('chord/schema.json === chord-runtime-js/schema.json (byte-for-byte)', () => {
    expect(runtimeSchema.length).toBeGreaterThan(0);
    expect(chordSchema).toBe(runtimeSchema);
  });

  it('chord/capabilities.json === chord-runtime-js/capabilities.json (byte-for-byte)', () => {
    expect(runtimeCaps.length).toBeGreaterThan(0);
    expect(chordCaps).toBe(runtimeCaps);
  });

  it('is load-bearing: a one-character drift between the copies is reported UNEQUAL', () => {
    // Proves the equality assertions above are not trivially green — mutating either
    // copy by a single byte must be reported as a mismatch (both directions).
    expect(chordSchema + ' ').not.toBe(runtimeSchema);
    expect(chordCaps.slice(1)).not.toBe(runtimeCaps);
  });
});
