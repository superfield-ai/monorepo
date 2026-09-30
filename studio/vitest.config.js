// vitest.config.js — test runner configuration.
//
// Enforces the project test-coverage invariants:
//   - passWithNoTests:false  => "no tests collected" is RED (exit-0 != tested).
//   - include is explicit: the framework/tooling tests under test/, each example
//     PRODUCT's own scenario under examples/**/tests (the flagship eval), plus the
//     chord-server-ts / chord-client-js conformance gates under their own tests dirs.
//   - generous timeouts because the e2e drives a real headless-Chromium harness.
import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    include: [
      'test/**/*.test.ts',
      'examples/**/*.test.ts',
      'chord-server-ts/**/*.test.ts',
      'chord-client-js/**/*.test.ts',
    ],
    passWithNoTests: false,
    testTimeout: 180000,
    hookTimeout: 60000,
    // The flagship e2e exercises the deterministic gates + executed cross-actor
    // journeys (the load-bearing coverage). The adversarial judge is ranking-only
    // (never a gate) and spawns a live local agent CLI, so it is forced OFF in tests
    // to keep them deterministic and offline — it degrades to heuristic ranking,
    // which the e2e already asserts. Run `npm run eval` to exercise the live judge.
    env: { SF_LLM_PROVIDER: 'off' },
  },
});
