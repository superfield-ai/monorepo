# 5. Behavioral retention and trustworthy evidence

[Contents](README.md) · [Previous](04-development-workflow.md) · [Next](06-integration-and-admission.md)

An accepted capability becomes a continuing obligation. Give its contract a stable identity, a version, executable witnesses, the introducing feature, and an explicit supported configuration. The plan remains the tracker; the contract index is derived evidence linked from it, not another task system.

For trunk `T` and proposed candidate `C`, the required behavior includes:

```text
obligations(C) = retained obligations(T)
               + newly accepted obligations
               - explicitly authorized retirements or replacements
```

Ordinary implementation cannot authorize its own removal of an obligation. A behavior change that was already authorized can supply a replacement contract; the same decision need not be asked again. An unapproved product change goes to the owner under the current strategy.

In each affected area, run the retained acceptance witnesses against the candidate, plus new acceptance cases. Prefer public behavior: requests, CLI operations, persisted state, permissions, failure responses, and observable side effects. Stable external witnesses survive internal refactoring better than freezing every unit test forever. Unaffected obligations can retain earlier evidence only through the [selection and reuse rules](07-ast-and-ci-selection.md).

Example: A adds pagination; B adds filtering. Both branches work alone. B's conflict resolution replaces A's query path with its older version. The merged program compiles and B's filter tests pass. Admission still requires A's pagination cases and new pagination-with-filter cases. If B also deletes A's test, the inventory and contract checks refuse that deletion before the merge can use the reduced suite.

For concurrent contributions, compare the base, each branch's intended behavior, and the combined candidate. A changed implementation need not retain identical source text, but it must retain the accepted effects unless their replacement was authorized. Tests alone cannot infer all intended effects; the independent reviewer checks the intent and the contract coverage, including interactions neither worker tested.

Where a new contract is the main evidence for a feature, demonstrate that it detects the missing behavior: run it against the prior implementation when meaningful, or inject a targeted defect in a scratch candidate. The failure must be the intended assertion. An unavailable compiler, setup crash, or missing fixture is not a successful defeat run. For interacting changes, removing one contribution from the combined candidate is often a useful defeat case.

## Test changes and result integrity

Total test counts are insufficient. Deleting a valuable test and adding a trivial one leaves the count unchanged. An early return can produce a reported pass without exercising the feature. A changed snapshot can simply bless a regression.

The trusted harness should compute an inventory from the expected configuration and compare base and candidate. Record package, target, test identity, relevant feature/platform configuration, and test/fixture content identity. Compare that inventory with observed test starts and terminal outcomes. Keep file checks, behavior tests, excluded tests, reused results, and unknown outcomes distinguishable.

Flag changes to assertions, expected outputs, snapshots, helpers, discovery patterns, `cfg`/feature settings, ignore/skip lists, timeouts, test commands, dependency metadata, and early-return paths for review. Parsing finds many of these changes; it cannot decide their legitimacy or prove that an assertion is meaningful.

Use three controls together:

1. **Retention.** Existing accepted behavioral witnesses are selected from the trusted baseline. Where feasible, execute them from a separate read-only test bundle against candidate artifacts. Adapting a witness to a changed interface requires review of its preserved meaning.
2. **Independent test review.** The verifier sees the code diff, test diff, changed expectations, retained contracts, and failure history. It can add challenge cases in its own workspace. Its approval is bound to the candidate and reviewed test changes.
3. **Trusted orchestration.** The branch cannot supply its own authoritative green JSON, reduce its required test list, grant itself a waiver, or replace the collector that judges its run. The runner controls invocation and result collection outside the candidate's writable sandbox.

A reviewer can report a concrete defect outside a feature's checklist by citing an existing invariant or observable regression. An invalid response remains unknown and gets a bounded clarification or another reviewer. Different sessions and permissions create useful separation; merely changing an agent ID does not.

No runner can infer semantic adequacy from process exit codes alone. Arbitrary candidate code may still contain misleading tests, so retained witnesses, review, and targeted defeat runs remain necessary. The present same-user flowd deployment also remains **advisory**, as the strategy states. Stronger controls should not be labelled protected evidence until authority and writable state are actually separated.

Changes to the gate itself are validated by the previously trusted gate and independent fixtures. A candidate gate may run in shadow, but cannot authorize its own promotion. Intentional policy changes need an explicit policy revision and the authority already required for that revision.

---

[Contents](README.md) · [Previous](04-development-workflow.md) · [Next](06-integration-and-admission.md)
