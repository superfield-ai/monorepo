# 7. AST analysis, Sharp, and CI selection

[Contents](README.md) · [Previous](06-integration-and-admission.md) · [Next](08-failures-and-recovery.md)

### What exists today

[Sharp's README](../../../crates/sharp/README.md#what-is-built-and-what-is-specified-only) distinguishes built projections, dilemmas, landing, and path footprints from specified symbol footprints and write-time admission. [The rust-analyzer client](../../../crates/sharp/src/rust_analyzer_client.rs) supplies a useful LSP transport and reference queries; it is not an already complete inter-crate test-impact index. [The engineering plan](../../../crates/sharp/docs/engineering-plan.md#65-the-rust-analyzer-client) explicitly records the absent call hierarchy.

The existing `land` implementation's [regate decision](../../../crates/sharp/src/land.rs) intersects changed trunk paths with the footprint. That rule does not establish that every behavioral input of a test is unchanged. Likewise, the detected default gate may be `cargo check`. Those capabilities are useful building blocks, but do not replace forgectl's behavioral admission policy.

### Separate the questions

| Use of analysis    | Question                                                                      | Safe consequence                                                                                             |
| ------------------ | ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| Planning           | Will these agents probably collide?                                           | Schedule, warn, or adjust ownership. Incomplete observations must not narrow the declared envelope mid-work. |
| Composition        | Can these source transformations be combined without structural interference? | Construct a candidate or produce a named dilemma. Still validate behavior.                                   |
| CI selection/reuse | Can this change alter this check's result?                                    | Omit or reuse the check only with a supported dependency/completeness argument. Otherwise widen.             |

A caller may not structurally depend on a callee's body for rename composition, while its behavioral tests absolutely depend on that body. Agent file-read logs, structural-operation footprints, and runtime dependencies are different data. Do not reuse one graph's independence claim as another graph's certificate.

Sharp's [semantic-patch design](../../../crates/sharp/docs/semantic-patches.md#soundness-and-the-tri-state-certificate) gives the right discipline: unknown is explicit, and an empty reference answer is not proof of independence. Even a complete structural independence result does not establish preservation of a protocol invariant, resource budget, or ordering requirement. Overlap identifies potential interference; it need not mean the two intended behaviors are incompatible.

### Derive dynamic scheduling relationships and required checks

The analysis supplies two related outputs: a live dependency/interference graph between pending changes, and the checks required for each composition. Dynamic lanes are views derived from that graph; check selection determines the evidence required for admission. The scheduling and check graphs need different completeness arguments, even when they share underlying facts. A CI profile remains the execution recipe and is not itself an independence certificate.

Use the package graph first, including reverse consumers, embedded documents, tool invocations, fixtures, and declared resources. A shared-library change can join previously independent streams, while two changes in the same package can remain independent when the supported analysis establishes it. Unknown placement or a policy/toolchain change creates a broad scope or global barrier. Lane membership follows the current relationships rather than a permanent product/domain map.

For a batch, take the union of its members' effects and the relevant predecessor changes, then account for interactions. For a split batch or a lane whose trunk base moved, recompute the required set and invalidate changed inputs. Shared cheap formatting checks need not make every change one lane when their inputs can be partitioned; repository-wide aggregate invariants still need evidence on the final composition.

The AST work may later refine both outputs within supported cases. Shadow-check scheduling-edge derivation as well as test selection: a missed cross-lane dependency can invalidate evidence even if the isolated test selections were correct. Activation must explicitly cover whichever optimization the shadow evidence supports.

### Extend the existing selection feature

`ci-merge-runs-select-by-symbol-graph` already requires calls, trait implementations, re-exports, a package fallback, TypeScript support or fallback, shadow mode, an owner-approved report before enforcement, and a nightly backstop. Its named fallback cases include macros, `build.rs`, `cfg`, `include_str!`, generic/trait signature changes, public API changes, and analyzer errors. Retain those requirements.

Proposed clarifications for that same feature, rather than a duplicate task:

1. **Version both graphs.** Analyze base and candidate, including removed symbols and edges. The union of relevant old and new dependencies prevents a deletion from erasing the evidence that a consumer was affected. Pin analyzer version, configuration, target, features, and snapshot identity.
2. **Map through real consumers.** Include calls, types, constants, trait dispatch, re-exports, fixtures, generated inputs, subprocess/tool dependencies, and declared shared resources. Runtime coverage can add edges; absence in one trace cannot prove irrelevance.
3. **Preserve all check types.** New or changed tests must run. Required formatting, compile, contract, integration, shell, browser, and documentation checks keep their own dependency rules. Symbol selection is not a replacement for them.
4. **Widen on incomplete analysis.** Unsupported code, an incomplete index, unmodeled external input, a new test without a map, or ambiguous identity selects the package closure, then the configured full set when even package coverage is uncertain. Public interfaces retain the existing broad fallback.
5. **Analyze the actual composition.** The candidate and its predecessor changes determine impact, not just the developer's isolated branch.
6. **Recompute outside the candidate.** An agent cannot claim an empty selection, remove dependency declarations, or substitute a graph to lighten its own gate. Changes to the selector, registry, or relevant metadata are themselves broadly checked.
7. **Measure meaningful misses.** Shadow reports compare predicted selection with failures in the wider run on the same candidate. Also inject defects behind trait edges, deleted edges, fixtures, and cross-language boundaries. A week of all-green runs is weak evidence about failure detection.

A zero-miss shadow sample is an adoption input, not a mathematical soundness proof. Keep narrowing confined to the analyzer's supported cases and retain fallback after activation. Any observed miss disables the affected optimization until fixed; the full-run backstop then helps discover gaps, rather than serving as permission to knowingly omit required checks.

Test-result caching is a later extension. A cache key must cover the check, implementation dependency closure, fixtures, configuration, tools, image, and relevant execution inputs. Uncontrolled time, external state, nondeterministic schedules, or shared resources can make a result non-reusable. Reusing compiled artifacts and reusing a passing behavioral result have different preconditions.

---

[Contents](README.md) · [Previous](06-integration-and-admission.md) · [Next](08-failures-and-recovery.md)
