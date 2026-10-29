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

### Carry evidence forward when trunk advances

A feature passes CI on candidate `C = T1 + F`. Trunk then advances to `T2` before `F` lands. The new candidate is `C' = T2 + F`. The green result on `C` may still hold for `C'`. Today only one case is proven: [`ci-green-survives-docs-only-trunk-merge`](../../engineering-strategy.md#what-ci-evidence-covers) carries a green across a clean, docs-only trunk delta and runs the docs profile on the merged head. Every other trunk delta forces a full rerun. That rule is safe and costly: the historical study attributes up to 17.8 lane hours in one day to reruns after trunk catch-up merges ([chapter 2](02-evidence.md)). This section generalises the docs-only rule to any trunk delta, one check at a time, and keeps its fail-closed shape.

**The unit of evidence is a check, not a run.** A check is one independently reusable result: one package's tests, one lane's gate, one file check, one browser group. A run produces one result per check it executed. Today's test report records aggregate counts and the selected package list, not per-package outcomes. Per-check outcomes are the first change this policy needs.

**Each check result is bound to its input fingerprint.** The trusted tooling computes it, never the candidate. It hashes:

| Input                          | What it covers                                                                                                                          |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------- |
| The check's dependency closure | The files of the package and of every package it depends on through normal, dev, and build edges, plus `builds` and `bun` declarations. |
| Embedded and read inputs       | Documents read by `include_str!`, fixtures, test data, generated inputs, and declared shared resources.                                 |
| Global inputs                  | `Cargo.lock`, the workspace manifest, `ci/`, `scripts/`, `.forgectl.yaml`, the selector, and the report collector.                      |
| Execution environment          | Toolchain, CI image digest, node registry image pins, capabilities, and the check's own command.                                        |

The closure comes from trunk's selector, the same one [`ci-selection-verified-and-shown-by-forgectl`](../../engineering-strategy.md#package-scoped-merge-runs) recomputes. It is evaluated on both `C` and `C'`, and the union is used, so a deleted edge cannot hide a consumer.

**The reuse rule.** For each check that `C'` requires, the tooling decides one of three outcomes:

| Condition                                                                                       | Outcome                                                            |
| ----------------------------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| The check passed on `C`, and its fingerprint on `C'` equals its fingerprint on `C`              | **Reuse.** Link the result on `C` to the admission record of `C'`. |
| The fingerprint differs, the check did not run on `C`, or the check is new in `C'`              | **Rerun** the check on `C'`.                                       |
| The fingerprint cannot be computed, the closure is unplaceable, or any precondition below fails | **Unknown.** Fail closed: rerun the full required set on `C'`.     |

A trunk delta that reaches none of a check's inputs leaves that check's fingerprint unchanged, so the result carries. A delta that reaches a shared library changes the fingerprint of every check that depends on it, so those checks rerun and the rest carry. Checks that the trunk delta reaches but `F` does not were validated by trunk's own admission. They are not part of `F`'s obligation.

**Preconditions.** Reuse is refused, and the whole required set reruns, when any of these holds:

- `C'` is not a clean merge of `T2` and the green head: a conflict was resolved, or the merge holds an edit. This is the docs-only rule's existing condition.
- The branch has a commit of its own after the green.
- Any global input changed between `C` and `C'`. A lockfile, toolchain, image, selector, collector, or CI-policy change is a barrier, as [chapter 6](06-integration-and-admission.md#global-barriers-and-capacity) defines.
- The result on `C` predates fingerprint recording, carries no per-check outcome, or came from a run with an open infrastructure classification.
- The check is marked non-reusable. A check with uncontrolled time, external state, or shared mutable resources reruns every time.
- The check's test is under an open flake audit ([chapter 8](08-failures-and-recovery.md#audit-suspected-flakes-skip-provisionally-and-keep-a-recheck-log)). A pass from an audited test is not reusable evidence.

**Always rerun on `C'`.** Repository-wide aggregate checks run on the composed head every time: formatting, licensing and dependency boundaries, doc conformance, the dependency audit, and the CI configuration guard. They are cheap, and their input is the whole tree. The docs-only rule still runs the docs profile for the same reason.

**Evidence is preserved, never relabelled.** The run on `C` stays an immutable record of `C`. The admission record of `C'` lists every required check with either a run on `C'` or a reuse link. The link names the source run, its candidate, and the matching fingerprint. `show-feature` and `merge-feature` print that list, as the `CI coverage` line already does for the docs-only case. A reuse link is evidence about `C'`'s inputs. It is not a claim that `C'` was executed.

**Shadow before enforcing.** For a sample of carried candidates, run the full required set anyway and compare. A check the rule would have reused that fails on `C'` is a reuse miss. A miss disables reuse for the class of input that missed until the closure gains the missing edge, the same treatment a selector finding gets.

#### What YAML can express and what tooling must enforce

| Concern                                  | YAML or declarations can express                                                              | Tooling must enforce                                                                                             |
| ---------------------------------------- | --------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| Turning reuse on                         | A trunk-pinned `.forgectl.yaml` mode: `off`, `shadow`, or `enforce`                           | Read it from trunk only; a branch cannot enable reuse for itself.                                                |
| What counts as a check                   | Profiles and their commands; package metadata `builds` and `bun`; non-Cargo package manifests | Per-check outcomes in the runner-owned report; a missing outcome is unknown, never reused.                       |
| Global inputs and barriers               | A trunk-pinned list of barrier paths beyond the selector's built-in ones                      | Fingerprint them on every decision; any change refuses all reuse.                                                |
| Non-reusable and always-run checks       | Trunk-pinned lists naming them                                                                | Apply the lists from trunk; a branch's edit to them never governs its own admission.                             |
| Maximum evidence age, shadow sample rate | Trunk-pinned numbers                                                                          | Apply them, and record each sampled comparison and each miss.                                                    |
| The workctl flow's response              | A step that reads `check-merge-ready` and branches: merge, run the named partial set, or wait | The partial set itself, its verification, and the decision. A prompt asking an agent to judge reuse is advisory. |
| Closure and fingerprint computation      | Nothing                                                                                       | Compute from trunk's selector on both trees, outside the candidate, and fail closed on any error.                |
| Clean-merge and own-commit preconditions | Nothing                                                                                       | Check from git, as the docs-only rule already does.                                                              |
| Partial execution                        | Nothing beyond the existing command                                                           | Pass the rerun set to the gate, then verify the report executed exactly that set plus the always-run checks.     |
| Reuse links and admission records        | Nothing                                                                                       | Store immutable per-check results and links; print them; refuse admission on any unlinked required check.        |

[`ci-per-check-evidence-carry-forward`](../../engineering-strategy.md#per-check-evidence-carry-forward) added the keys of the first rows (`ci.evidence_reuse` with `mode`, `non_reusable`, `barriers`, and `max_age_hours`), the fingerprints, the per-check decisions, and the reuse links, in shadow mode only: `enforce` acts as `shadow` and nothing gates on a reused result. The partial execution and its verification belong to the later feature that turns enforcement on. The rule is a behavior of `run-ci`, `check-merge-ready`, and `merge-feature`, so it ships as a ctl release and holds once that release is on `PATH`. Until then, the docs-only rule and full reruns stay in force.

**Priority.** The measured day gives this rule little to carry: 40 of 50 stale cases touched a global input ([chapter 2](02-evidence.md)), and a merge queue removes staleness without it. It is specified here so the docs-only rule has a general form. It is item 9 of phase B in [chapter 10](10-adoption-and-validation.md). This policy is the narrow, near-term form of test-result reuse: it compares two composed candidates of one feature against a trusted closure. General result caching across features follows the stricter cache-key rule below.

Test-result caching is a later extension. A cache key must cover the check, implementation dependency closure, fixtures, configuration, tools, image, and relevant execution inputs. Uncontrolled time, external state, nondeterministic schedules, or shared resources can make a result non-reusable. Reusing compiled artifacts and reusing a passing behavioral result have different preconditions.

---

[Contents](README.md) · [Previous](06-integration-and-admission.md) · [Next](08-failures-and-recovery.md)
