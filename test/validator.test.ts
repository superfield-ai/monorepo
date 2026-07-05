// test/validator.test.ts — deterministic spec-validator unit tests (protocol §5).
//
// Pure node tests over the SAME isomorphic validator the runtime self-heals with
// and the eval gates use. No browser, no server. Asserts the exact diagnostic
// `kind`s the integration contract promises for each failure class.
import { describe, it, expect, beforeAll } from 'vitest';
import { readFile } from 'node:fs/promises';

import { validateSpec } from '../chord-runtime-js/validator.js';
import * as registry from '../chord-runtime-js/registry.js';

let schema: any;
let baseline: any;
let navSurface: any;
let capabilitiesArtifact: any;

beforeAll(async () => {
  const read = (p: string) => readFile(new URL(p, import.meta.url)).then((b) => JSON.parse(b.toString()));
  [schema, baseline, navSurface, capabilitiesArtifact] = await Promise.all([
    read('../chord-runtime-js/schema.json'),
    read('../examples/markdown-editor/tests/fixtures/baseline.json'),
    read('../examples/markdown-editor/tests/fixtures/nav-surface.json'),
    read('../chord-runtime-js/capabilities.json'),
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

  it('the unknown-capability diagnostic is defined against the normative registry (chord-runtime-js/capabilities.json, §7)', () => {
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

describe('validateSpec — the no-logic guarantee (C1/C2) is enforced, not just declared', () => {
  // The whole premise of the protocol is that a spec is DATA, never LOGIC: a surface
  // node may not carry control-flow keys and no object key may be a control-flow word.
  // schema.json bans them via $defs.node.not (control-flow keys) and $defs.safeKey /
  // propertyNames (control-flow key NAMES); validator.js implements the 'not' and
  // 'propertyNames' subset. These cases feed specs that smuggle logic in and assert the
  // validator emits the rejection diagnostic — so a regression that stopped rejecting an
  // `if`/`expr`/`script`/`eval` node turns the required CI `test` job RED instead of
  // shipping green.

  // Every control-flow key $defs.node.not bans. Each is placed on a real surface node in
  // a clone of the valid baseline; the validator must reject via the `not` keyword.
  const BANNED_NODE_KEYS = [
    'if', 'cond', 'condition', 'loop', 'for', 'each', 'while',
    'when', 'then', 'else', 'switch', 'case',
    'expr', 'expression', 'script', 'eval', 'compute', 'fn', 'exec',
  ] as const;

  it.each(BANNED_NODE_KEYS)(
    'rejects a surface node carrying the banned control-flow key "%s" ($defs.node.not)',
    (key) => {
      // Valid baseline, mutated to smuggle a control-flow key onto a real surface node.
      const spec = JSON.parse(JSON.stringify(baseline));
      const target = spec.surfaces.desktop.children[0];
      target[key] = { smuggled: 'logic' };

      const r = validateSpec(spec, { schema, registry });
      expect(r.ok).toBe(false);

      // The `not` engine (validator.js:177-183) must fire with a diagnostic whose path
      // points at the offending node itself — proving the anti-logic guarantee executed,
      // not merely the generic additionalProperties:false rejection.
      const notDiag = r.diagnostics.filter(
        (d: any) => d.kind === 'schema' && /forbidden schema \(not\)/.test(d.message),
      );
      expect(notDiag.length).toBeGreaterThan(0);
      expect(notDiag.some((d: any) => d.path === 'surfaces.desktop.children[0]')).toBe(true);
    },
  );

  it('rejects an AC-named banned key (if/expr/script/eval) with a schema diagnostic at the node', () => {
    // Direct restatement of AC #1 over the four keys it names, so the acceptance
    // assertion is legible independently of the exhaustive it.each above.
    for (const key of ['if', 'expr', 'script', 'eval']) {
      const spec = JSON.parse(JSON.stringify(baseline));
      spec.surfaces.desktop[key] = 'nope';
      const r = validateSpec(spec, { schema, registry });
      expect(r.ok, `banned key ${key} must be rejected`).toBe(false);
      const atNode = r.diagnostics.filter(
        (d: any) => d.kind === 'schema' && d.path.startsWith('surfaces.desktop'),
      );
      expect(atNode.length, `schema diagnostic at the offending node for ${key}`).toBeGreaterThan(0);
    }
  });

  it('rejects a control-flow WORD used as an object key via $defs.safeKey / propertyNames', () => {
    // props keys are constrained by propertyNames:{$ref:safeKey}; safeKey bans the
    // control-flow vocabulary. A banned key NAME (value itself is a legal string) can
    // only be rejected by the propertyNames→safeKey.not.enum path — isolating that
    // engine (validator.js:149-153) from the node-level `not`.
    const spec = JSON.parse(JSON.stringify(baseline));
    spec.surfaces.desktop.children[0].props.expr = 'still-a-plain-string';

    const r = validateSpec(spec, { schema, registry });
    expect(r.ok).toBe(false);
    const keyDiag = r.diagnostics.filter(
      (d: any) => d.kind === 'schema' && /<key:expr>/.test(d.path) && /forbidden schema \(not\)/.test(d.message),
    );
    expect(keyDiag.length).toBeGreaterThan(0);
  });

  it('flags a node props.rowAction referencing an undeclared action (unknown-capability)', () => {
    // Collection primitives carry per-row navigation as props.rowAction (validator.js:252-260).
    // A rowAction naming an action the spec never declares must be diagnosed.
    const spec = JSON.parse(JSON.stringify(baseline));
    spec.surfaces.desktop.children[0].props.rowAction = 'ghostAction';

    const r = validateSpec(spec, { schema, registry });
    expect(r.ok).toBe(false);
    const rowDiag = r.diagnostics.filter(
      (d: any) =>
        d.kind === 'unknown-capability' &&
        d.path === 'surfaces.desktop.children[0].props.rowAction' &&
        /is not a declared action/.test(d.message),
    );
    expect(rowDiag.length).toBe(1);
  });

  it('flags a views.*.rowAction referencing an undeclared action (unknown-capability)', () => {
    // View-level rowAction (validator.js:294-304). The baseline docList view uses the
    // reserved `open` nav intent; re-point it at an undeclared action and it must flag.
    const spec = JSON.parse(JSON.stringify(baseline));
    spec.views.docList.rowAction = 'ghostAction';

    const r = validateSpec(spec, { schema, registry });
    expect(r.ok).toBe(false);
    const viewDiag = r.diagnostics.filter(
      (d: any) =>
        d.kind === 'unknown-capability' &&
        d.path === 'views.docList.rowAction' &&
        /is not a declared action/.test(d.message),
    );
    expect(viewDiag.length).toBe(1);
  });
});
