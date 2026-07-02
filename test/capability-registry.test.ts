// test/capability-registry.test.ts — the normative capability registry (§7).
//
// Offline, no browser, no server. Proves fabric/capabilities.json is the machine-
// checkable capability registry docs/protocol.md §7 promises, and that every place
// capability knowledge lives in the repo is provably consistent with that one
// artifact:
//   - fabric/registry.js CAPABILITIES (the isomorphic mirror the validator consumes),
//   - studio/server-ext.ts GATED_CAPABILITIES + INTENT_CAPABILITY (token gating + the
//     intent-capability matrix),
//   - server/session.ts OP_CAPABILITY (wire op -> required capability).
//
// Loud-skip: there is no skip path. The artifact is read from disk with a plain
// JSON.parse; if it is missing or malformed the test FAILS (not skips). Runs under
// SF_LLM_PROVIDER=off in the single required CI `test` job.
import { describe, it, expect, beforeAll } from 'vitest';
import { readFile } from 'node:fs/promises';

import * as registry from '../fabric/registry.js';
import { GATED_CAPABILITIES, INTENT_CAPABILITY } from '../studio/server-ext';
import { OP_CAPABILITY } from '../server/session';

// The capability token pattern the schema enforces (fabric/schema.json $defs.capability).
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
  // language does after GET /fabric/capabilities.json.
  const raw = (await readFile(new URL('../fabric/capabilities.json', import.meta.url))).toString();
  artifact = JSON.parse(raw);
  entries = artifact.capabilities as CapabilityEntry[];
  tokens = entries.map((e) => e.token);
});

describe('fabric/capabilities.json — shape', () => {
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

describe('fabric/capabilities.json — sync with fabric/registry.js CAPABILITIES', () => {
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

describe('fabric/capabilities.json — consistency with the server capability surfaces', () => {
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
