// vamp/clients/verdict-client.ts — a BROWSER-FREE, SERVER-FREE ConformanceClient
// adapter for the VERDICT-LEVEL conformance profile (VECTOR-FORMAT.md §5).
//
// This is the reference verdict-only implementation of the `ConformanceClient`
// port (vamp/conformance-runner.ts): it proves the runner's `--client <module>`
// CLI path end-to-end for a headless, non-rendering engine (the stand-in for a
// non-JS engine such as `chord-server-rs`). It observes a vector by running the
// reference deterministic validator on `vector.spec` and projecting ONLY classes
// (a) `verdict` + (b) `diagnosticKinds` — exactly the two classes a verdict-only
// engine is contracted on (§5.1). It emits NO accessibility / capabilityIntents /
// propagation, so per the grader's absent-field rule (§2.6) it is graded ONLY
// against vectors whose expected halves pin just (a)+(b) — i.e. the verdict-level
// profile under chord/conformance/vectors/verdict/. Pointed at the flagship
// fixtures (which assert c/d/e) it would correctly FAIL those classes — never a
// false green.
//
// It needs no browser and no server: there is no DOM, no /ws transport, no live
// network. `observe` is a pure function of `(spec, seed=none)` — the validator is
// the only input, matching §3.4's "deterministic, no network during observation".
//
// The runner imports NOTHING from this module or from chord-runtime-js/ directly
// (the boundary AC);
// this client is dynamic-imported by the CLI (`--client <module>`) and MAY import
// the reference validator, because it IS the implementation under test.

import { loadDeps } from '../gates';
import { diagnosticKindSet } from '../grading';
import type {
  ConformanceClient,
  ConformanceClientFactory,
  Vector,
} from '../conformance-runner';
import type { SemanticObservation } from '../observation';

/**
 * Reproduce the reference validator's OBSERVED verdict + diagnostic-kind set for
 * one spec (VECTOR-FORMAT.md §5.1). `validateSpec` (chord-runtime-js/validator.js) applies,
 * in order: the version-skew compat check (with the empty/missing-`runtimeVersion`
 * carve-out — §5.1(1)), the deterministic draft-2020-12 subset schema check, then
 * the registry-aware semantic passes (unknown-component / unknown-capability /
 * missing-binding). Only the `kind` membership is graded (§2.2), so message/path
 * are dropped here; the set is sorted purely for a stable report.
 */
function observeVerdict(
  validateSpec: (spec: Record<string, any>, deps: any) => { ok: boolean; diagnostics: Array<{ kind: string }> },
  deps: { schema: any; registry: any },
  spec: Record<string, any>,
): SemanticObservation {
  let validation: { ok: boolean; diagnostics: Array<{ kind: string }> };
  try {
    validation = validateSpec(spec, { schema: deps.schema, registry: deps.registry });
  } catch (err: any) {
    // A validator that throws is an observed REJECT with a schema diagnostic — never
    // a silent pass (mirrors vamp/gates.ts' defensive catch).
    validation = { ok: false, diagnostics: [{ kind: 'schema' }] };
  }
  return {
    // class (a) — accept iff zero diagnostics, identical to validateSpec(...).ok.
    verdict: validation.ok ? 'accept' : 'reject',
    // class (b) — the deduplicated, sorted SET of diagnostic kinds (kind only).
    diagnosticKinds: [...diagnosticKindSet(validation.diagnostics)].sort(),
    // classes (c)/(d)/(e) are intentionally OMITTED — a verdict-only engine does
    // not produce them; the grader's absent-field rule (§2.6) leaves them ungraded
    // for this profile's vectors, which pin only (a)+(b).
  };
}

/**
 * The verdict-level client factory. `open` loads (and caches) the reference
 * validator dependencies once via vamp/gates.ts `loadDeps` (validator + schema +
 * registry) and returns a client whose `observe` is a pure verdict/diagnostic-kind
 * projection. `serverUrl` is accepted but ignored — this client never opens a wire.
 */
const verdictClientFactory: ConformanceClientFactory = {
  async open(_opts: { serverUrl?: string } = {}): Promise<ConformanceClient> {
    const { validateSpec, schema, registry } = await loadDeps();
    return {
      observe(vector: Vector): SemanticObservation {
        return observeVerdict(validateSpec as any, { schema, registry }, vector.spec);
      },
    };
  },
};

export default verdictClientFactory;
