// test/validator.test.ts — deterministic spec-validator unit tests (CONTRACTS §3).
//
// Pure node tests over the SAME isomorphic validator the runtime self-heals with
// and the eval gates use. No browser, no server. Asserts the exact diagnostic
// `kind`s the integration contract promises for each failure class.
import { describe, it, expect, beforeAll } from 'vitest';
import { readFile } from 'node:fs/promises';

import { validateSpec } from '../fabric/validator.js';
import * as registry from '../fabric/registry.js';

let schema: any;
let baseline: any;
let navSurface: any;
let capabilitiesArtifact: any;

beforeAll(async () => {
  const read = (p: string) => readFile(new URL(p, import.meta.url)).then((b) => JSON.parse(b.toString()));
  [schema, baseline, navSurface, capabilitiesArtifact] = await Promise.all([
    read('../fabric/schema.json'),
    read('../examples/markdown-editor/tests/fixtures/baseline.json'),
    read('../examples/markdown-editor/tests/fixtures/nav-surface.json'),
    read('../fabric/capabilities.json'),
  ]);
});

const kinds = (r: any) => r.diagnostics.map((d: any) => d.kind);

describe('validateSpec — valid specs pass', () => {
  it('accepts the baseline collaborative-markdown spec with zero diagnostics', () => {
    const r = validateSpec(baseline, { schema, registry });
    expect(r.ok).toBe(true);
    expect(r.diagnostics).toEqual([]);
  });

  it('accepts the nav-surface spec (the surface Agent A emits)', () => {
    const r = validateSpec(navSurface, { schema, registry });
    expect(r.ok).toBe(true);
    expect(r.diagnostics).toEqual([]);
  });

  it('accepts the studio capability matrix (studio.steer / studio.publish actions)', () => {
    // Phase 3b: the baseline declares steer/publish actions for the reviewer/operator
    // roles. The framework registry whitelists these capability names so the validator
    // accepts them (it never acts on their meaning — the studio does, C17).
    const spec = JSON.parse(JSON.stringify(baseline));
    expect(spec.actions.map((a: any) => a.capability)).toEqual(
      expect.arrayContaining(['studio.steer', 'studio.publish']),
    );
    const r = validateSpec(spec, { schema, registry });
    expect(r.ok).toBe(true);
    expect(r.diagnostics).toEqual([]);

    // ...but a capability NOT on the whitelist still flags unknown-capability (the
    // matrix did not relax the whitelist into a free-for-all).
    spec.actions.push({ name: 'sneak', capability: 'studio.exfiltrate' });
    const bad = validateSpec(spec, { schema, registry });
    expect(bad.ok).toBe(false);
    expect(kinds(bad)).toContain('unknown-capability');
  });
});

describe('validateSpec — malformed / unknown / missing-binding produce the right diagnostics', () => {
  it('flags a structurally malformed spec (missing required top-level field) with a schema diagnostic', () => {
    const broken = JSON.parse(JSON.stringify(baseline));
    delete broken.surfaces; // "surfaces" is required by the schema
    const r = validateSpec(broken, { schema, registry });
    expect(r.ok).toBe(false);
    expect(kinds(r)).toContain('schema');
  });

  it('flags an unknown component with an unknown-component diagnostic (C3)', () => {
    const bad = JSON.parse(JSON.stringify(baseline));
    bad.surfaces.desktop = { component: 'spaceship', props: { label: 'nope' } };
    const r = validateSpec(bad, { schema, registry });
    expect(r.ok).toBe(false);
    expect(kinds(r)).toContain('unknown-component');
  });

  it('flags an unresolvable binding root with a missing-binding diagnostic (C4)', () => {
    const bad = JSON.parse(JSON.stringify(baseline));
    bad.surfaces.desktop = {
      component: 'data-table',
      bind: 'Ghost.rows', // "Ghost" is not an entity and not "session"
      props: { label: 'phantom' },
    };
    const r = validateSpec(bad, { schema, registry });
    expect(r.ok).toBe(false);
    const missing = r.diagnostics.filter((d: any) => d.kind === 'missing-binding');
    expect(missing.length).toBeGreaterThan(0);
    expect(missing[0].path).toMatch(/bind/);
  });

  it('flags an action referencing an unknown capability (C2/C3)', () => {
    const bad = JSON.parse(JSON.stringify(baseline));
    bad.actions = [{ name: 'save', capability: 'entity.teleport', entity: 'Document' }];
    const r = validateSpec(bad, { schema, registry });
    expect(r.ok).toBe(false);
    expect(kinds(r)).toContain('unknown-capability');
  });

  it('the unknown-capability diagnostic is defined against the normative registry (fabric/capabilities.json, §7)', () => {
    const kindsOf = (spec: any) => validateSpec(spec, { schema, registry }).diagnostics.map((d: any) => d.kind);
    const registeredTokens: string[] = capabilitiesArtifact.capabilities.map((c: any) => c.token);
    expect(registeredTokens.length).toBeGreaterThan(0);

    // A minimal, schema-valid spec that declares ONE action carrying `capability` and
    // whose surface references NO action — so the only capability-whitelist check the
    // validator runs is on that declared action's token (isolated from action-reference
    // resolution, which shares the unknown-capability kind).
    const specWith = (capability: string) => ({
      name: 'cap-probe',
      runtimeVersion: '1',
      entities: [{ name: 'Document', fields: [{ name: 'id', type: 'id' }] }],
      surfaces: { desktop: { component: 'container' } },
      actions: [{ name: 'act', capability }],
    });

    // Positive: an action declaring EACH registered token validates clean — no
    // unknown-capability diagnostic (the registry entry is what makes it legal).
    for (const token of registeredTokens) {
      const r = validateSpec(specWith(token), { schema, registry });
      expect(r.ok).toBe(true);
      expect(r.diagnostics.map((d: any) => d.kind)).not.toContain('unknown-capability');
    }

    // Negative: a token ABSENT from the artifact flags unknown-capability. (Constructed
    // so it can never accidentally be registered — the vocabulary is frozen at five.)
    const unregistered = 'entity.exfiltrate';
    expect(registeredTokens).not.toContain(unregistered);
    expect(kindsOf(specWith(unregistered))).toContain('unknown-capability');

    // Regression: the baseline spec (whose declared capabilities are all registered)
    // still validates clean — additive verdict, no currently-legal spec regressed.
    expect(validateSpec(baseline, { schema, registry }).ok).toBe(true);
  });

  it('flags a runtimeVersion mismatch with a version-skew diagnostic (C7)', () => {
    const bad = JSON.parse(JSON.stringify(baseline));
    bad.runtimeVersion = '2'; // schema enum is ["1"] -> also a schema error; skew is reported too
    const r = validateSpec(bad, { schema, registry });
    expect(r.ok).toBe(false);
    expect(kinds(r)).toContain('version-skew');
  });
});
