# 10. Adoption, measurements, and validation

[Contents](README.md) · [Previous](09-tooling-and-plan.md) · [Next](11-prior-art.md)

The table is a proposed sequence, not new plan entries or a change to existing priorities. Each implementation would use the normal forgectl/workctl/flowd loop. Adopted decisions belong in the strategy, and detailed criteria belong in the existing plan.

| Stage                                 | Work                                                                                                                                                                                                                        | Evidence needed before relying on it                                                                                                                                    |
| ------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1. Establish the baseline             | Measure current package selection, browser coverage, failure classes, waiting, and actual scheduled runs. Preserve existing guards.                                                                                         | Recorded runs at named revisions and a current coverage inventory; no inference from a feature being marked merged.                                                     |
| 2. Preserve behavior and evidence     | Add retained contracts, test inventory/diff review, independent verdicts, and runner-owned evidence.                                                                                                                        | Defeat runs demonstrate that deleting, disabling, weakening, or falsely reporting a required check cannot admit a candidate.                                            |
| 3. Automate composition               | Derive dynamic lanes from the live dependency/interference graph; add pending batches, bounded pre-admission splitting, global barriers, durable identity, and restart reconciliation behind the existing merged-tree rule. | Independent lanes progress; failed batches leave trunk unchanged; affected graph descendants invalidate; barriers order all affected work; races refuse stale evidence. |
| 4. Develop symbol selection in shadow | Execute the existing `ci-merge-runs-select-by-symbol-graph` feature with the clarifications in [chapter 7](07-ast-and-ci-selection.md). It can progress alongside stages 2–3.                                               | Same-candidate wider comparisons and targeted defeat cases; the owner approval already required by its spec precedes activation.                                        |
| 5. Improve reuse and concurrency      | Measure expensive checks, complete their input declarations, and reuse or shard only where justified.                                                                                                                       | Equal required coverage, truthful per-check accounting, resource bounds, and measured end-to-end benefit.                                                               |

`workctl` should orchestrate roles, context, limits, and resumable waits. `forgectl` should own plan identity, obligations, admission, and completion. `flowd` should own isolated execution, capacity, trustworthy result custody, scheduling, and release canaries. Sharp should supply composition, structured differences, provenance, and dependency analysis within its demonstrated scope. Scripts should implement check mechanics; a branch-controlled script must not become the authority for its own result.

Do not introduce another workflow service or replace the VCS to get the first gains. The current single-plan design, content-addressed compilation cache, and package selector are useful assets. The nextest experiment is a reason to revisit execution parallelism only after relevant bottlenecks change and a controlled measurement justifies it. If reconsidered, preserve doctests explicitly: [nextest's documentation](https://nexte.st/docs/running/) still directs users to run them separately.

## Success measures and defeat cases

Success is retained useful behavior per unit of time and cost. Merge count and a falling red-run rate can both improve while coverage gets worse.

Measure feature intent-to-acceptance and candidate-ready-to-admission at median and tail; queue wait; agent, review, and CI cost; stale/rebuilt candidates; escaped regressions per admitted change; trunk recovery time; and capability losses. Also report added/removed/replaced obligations, changed or suppressed tests, actual executed identities, unknown outcomes, selection fallbacks, and misses per failure-bearing shadow case.

Keep the historical study's stale-run cost as an upper bound on avoidable work. Some repeats were necessary validation. Neither that number nor another company's queue speed establishes our future latency. Compare implementations at fixed revisions, equivalent required checks, and recorded resource conditions. Treat investigator and review time as real work.

Measure queue wait, batch size, speculative depth, split rounds and cost, oldest pending age, and admission throughput per lane. Record why each dependency, conservative interference edge, or global barrier exists. Track graph changes and lane creation, joining, and splitting against batch identity; lane-count growth alone is not success. Separate normal pending-batch failures from escaped trunk regressions in every reliability metric.

The acceptance corpus for the new workflow should include these cases:

| Deliberate fault                                                                     | Required result                                                                                |
| ------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------- |
| A and B pass independently but jointly violate a limit or invariant                  | The combined candidate fails before either invalid combined state becomes trunk.               |
| B's resolution removes A's capability and its test                                   | Retention and inventory checks refuse the candidate.                                           |
| A test becomes an early return, an ignored case, or a weaker snapshot                | Independent review/retained witness catches the lost assertion; counts alone are insufficient. |
| A branch forges a green report or deletes a selection edge                           | Trusted collection/recomputation refuses the claim.                                            |
| A trait edge, deleted symbol, or fixture dependency is omitted from the symbol graph | The shadow defeat case exposes the miss; narrowing stays disabled.                             |
| A failed predecessor leaves later green speculative results                          | The queue invalidates them and rebuilds or parks dependents.                                   |
| The queue crashes immediately before or after ref promotion                          | Recovery produces one reconciled admission, with no unverified ref movement.                   |
| A random race passes on its second attempt                                           | The original failure remains unresolved; retry is not automatic clearance.                     |
| A candidate makes a stable test flaky, then asks to skip it                          | Grading finds it stable on trunk; the skip is refused and the failure returns to the worker.   |
| A flaky skip passes its expiry date                                                  | The gate fails until the test is repaired or the skip is renewed with a fresh grade.           |
| A stub returns success without implementing the promised operation                   | Real integration/acceptance fails; the parent feature cannot close.                            |
| A full audit discovers a regression after admission                                  | Normal promotion is held; recovery is validated and any lost capability is visible.            |

Dynamic scheduling defeat cases must show that two independent changes within one crate can run concurrently; a new shared effect joins previously separate streams and invalidates affected evidence; removing a verified unnecessary edge restores concurrency; and an A–B–C interference chain does not unnecessarily serialize independent A and C. In-flight candidates must keep their immutable identities across every graph revision.

Additional batch and lane defeat cases must show that: a failed three-member batch never moves trunk before a passing subset is admitted; a failure in one lane does not stall a proven unrelated lane; a shared-library change orders all affected consumer lanes; a policy barrier invalidates every affected descendant; a lost CAS recomposes independent lane results with valid reuse or new checks; and passing checks from a larger batch cannot automatically authorize a changed subset. An A/B interaction failure must be recorded as such rather than mislabeling one member as individually broken.

These are proposed checks for the workflow implementation, not experiments executed by this document. The principal remaining uncertainties are how complete a practical symbol dependency graph can be, how much review catches beyond retained tests, and whether the saved reruns outweigh analysis and speculation costs. Those uncertainties can be measured while the current admission requirements remain in force.

## Capacity model for evaluation

Measure average lane-minutes consumed per admitted change, including invalidated and failed attempts. With `L` usable slots and `m` measured lane-minutes per change, the idealized capacity ceiling is `60 * L / m` changes per hour. Actual throughput is lower when dependencies, contention, arrivals, or review constrain it. Do not add median gate times as if they were mean service demand.

Record full lifecycle timestamps: need ready, scout complete, implementation start, candidate ready, enqueued, execution start, verdict, and admission. This exposes waiting previously hidden before a commit or sync. Track successful retained outcomes as well as completed plan items, so a fast foundation does not count as a delivered parent capability.

## Decisions needed for adoption

| Decision                                            | Proposed direction                                                                                                              | Where the adopted rule belongs                             |
| --------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------- |
| What may advance trunk                              | Matching candidate evidence, retained contracts, and valid independent review                                                   | Engineering strategy, CI evidence and roles                |
| Whether retry or quarantine can reduce coverage     | Only a graded flake on unchanged trunk code, as a provisional skip with a repair feature, an expiry, and a warning on every run | Engineering strategy, rules that keep the loop honest      |
| How candidate trees replace caught-up branch checks | Derive lanes from live work; validate pending batches and split before admission; use conditional reuse and atomic promotion    | Engineering strategy, merge protocol                       |
| When symbol selection may gate                      | Existing feature's shadow report and owner approval, limited to supported cases with fallback                                   | Existing symbol-selection feature and engineering strategy |
| What happens on suspect trunk                       | Hold affected lanes, globally while scope is unknown, and validate recovery                                                     | Engineering strategy, recovery policy                      |
| Who can alter contracts or review policy            | Reuse existing authorization; implementation cannot grant its own exception                                                     | Engineering strategy, roles and capabilities               |
| Harness release evidence                            | Preserve sandbox checks and add isolated CI-path canary evidence                                                                | ctl release canon and engineering strategy                 |

The proposed runtime schemas and command names require implementation design; the document does not assume that they already exist. Roll out each enforcement mechanism with its defeat cases, preserve the current gate during transition, and record operational evidence before relaxing redundant work.

---

[Contents](README.md) · [Previous](09-tooling-and-plan.md) · [Next](11-prior-art.md)
