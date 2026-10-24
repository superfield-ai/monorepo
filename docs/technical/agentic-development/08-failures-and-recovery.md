# 8. Failure handling, recovery, and harness releases

[Contents](README.md) · [Previous](07-ast-and-ci-selection.md) · [Next](09-tooling-and-plan.md)

Retries collect evidence. They do not erase the first failure. Record each attempt, seed, resource conditions, and whether it ran alone or in the original suite. Compare candidate and baseline where useful. A baseline that happens to fail too does not show that the candidate did not worsen it.

| Observation                                                      | Admission response                                                                                   |
| ---------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| Deterministic assertion failure                                  | Refuse the candidate and return the failure to its worker.                                           |
| Mixed pass/fail outcomes                                         | Hold as unresolved nondeterminism and start flake grading (below).                                   |
| Lost process, missing report, transport failure, or measured OOM | Unknown/interrupted; bounded infrastructure recovery and rerun. Persistent failure blocks admission. |
| Existing documented exclusion                                    | Preserve its explicit scope and coverage gap. Do not expand it implicitly.                           |
| Graded flake on unchanged trunk code                             | Provisional skip with a repair feature, an expiry, and a loud warning on every run (below).          |

If a required contract has no valid passing witness, either repair it or explicitly change the assurance commitment through the existing authority. A provisionally skipped test is not equivalent coverage, and the tooling says so on every run. The plan's `flaky-ci-tests-addrinuse-and-store-lock` is the model for the repair itself: it records concrete shared-resource causes, fixes, repeated runs, and amplified defeat cases, including where plain repetition failed to reproduce the old bug.

## Grade suspected flakes, then skip provisionally and loudly

Flaky tests are real and recurring: the historical study matched six reds to named plan flakes ([chapter 2](02-evidence.md)). Ignoring them costs whole runs; muting them silently loses coverage. The workflow below grades a suspected flake on evidence, permits a provisional skip only for a proven flake, and keeps every such skip visible until it is repaired.

1. **Grade on unchanged code.** A mixed outcome starts a harness-owned grading run. It executes the suspected test repeatedly on one fixed tree, image, and environment identity: alone, and inside its original test binary and suite. It runs the same schedule on the last admitted trunk. It records every outcome, seed, duration, and resource condition. Infrastructure outcomes count as neither pass nor fail. The repeat count is a tunable default, recorded on the receipt.
2. **Reach a verdict.** The grade is `flaky` only when the same test both passes and fails with no code change. All failures make it a deterministic failure, returned to the worker. All passes leave it unresolved: the original failure stays on record and recurs into grading if it appears again. A test that is flaky on the candidate but stable on trunk under the same schedule is a candidate regression, not a flake. The candidate cannot skip a test it made flaky.
3. **Skip provisionally.** A `flaky` grade on trunk code permits a provisional skip entry in the committed skip list, under a distinct `flaky` reason class. The entry names the exact test identity, the grading receipt, the plan feature that owns the repair, the obligations the test witnesses, and an expiry date. The strategy's rule holds: no skip without a plan feature that tracks it. The harness or coordinator adds the entry through the normal loop; the worker whose candidate tripped the test cannot add it inside that candidate.
4. **Keep running it off the admission path.** A provisionally skipped test leaves the required admission set. It still runs in the post-merge audit and the nightly run, and its outcomes accrue on the repair feature. The repair proves itself with the amplified repetition the grading used, alone and in the suite, plus a defeat run that reproduces the old cause where feasible.
5. **Warn loudly.** Every CI run prints a banner listing each flaky skip with its age, owning feature, and expiry. The test report carries the entries under `skipped` with reason class `flaky`. `forgectl show-plan`, `show-feature`, and `check-merge-ready` print the count and the names. An admission whose retained obligations include a skipped witness says that obligation is running with reduced coverage. The gate fails the day after an entry expires, and on an entry whose test no longer exists or whose repair feature has closed, as `ci/cargo-audit-ignore.toml` review dates already do. The active count is a loop health metric with an owner-set ceiling.

Renewing an expired entry needs a fresh grading receipt and the authority that changes assurance commitments. A skip that keeps renewing is a decision about coverage, and it belongs to the owner.

## Pending batch failures and escaped regressions

A normal batch failure occurs on a private candidate. The failed candidate leaves trunk unchanged while the queue splits it and validates useful subsets. Hold or rebuild only affected lane descendants; unrelated lanes may continue. [Chapter 6](06-integration-and-admission.md) defines this ordinary integration path.

If monitoring or a wider audit finds a credible unexplained regression on trunk, immediately hold promotion in affected scopes. Hold globally while the impact cannot be bounded; once trustworthy dependency evidence establishes containment, unaffected lanes may proceed. Other agents may continue isolated work on a recorded last-good base, but that work is revalidated against the recovered trunk. Build a recovery candidate that restores the obligations, test it, then promote it. Post-admission bisection is an exceptional diagnostic for an escaped regression. It does not describe ordinary pending-batch splitting, and interactions or nondeterminism can defeat a single-culprit assumption in either path.

A revert is a new candidate with dependencies and acceptance obligations. If it removes a delivered capability, that capability becomes visibly unavailable/reopened rather than remaining falsely complete. Prefer a forward repair that preserves it when practical. Automatic recovery must not silently choose which accepted feature to sacrifice. Keep the existing restrictions on backward ref movement and backup separate from recovery policy.

Post-merge audits remain valuable for broader configurations, long stress runs, escaped regressions, and selector validation. Newly discovered coverage gaps become explicit work. Required pre-merge checks do not move there to meet a latency target.

## Canary the tools that run the loop

The measured ctl 0.14.0 incident exposed an execution path that the installed release had not exercised. The recorded interruption lasted 44 minutes to the workaround merge and 93 minutes to the root-cause merge. A successful build or agent-sandbox test did not establish that CI report handling worked under the new daemon.

Before promoting a harness release, exercise the candidate binaries through the owning install/release tooling with a private socket, state directory, and resource ownership. The canary must not reconcile or remove live runs owned by the installed daemon. Keep candidate and installed execution isolated, and compare them on the same immutable inputs.

The canary should cover a docs run, a ctl run, a scoped package change, report collection, cancellation, and the relevant scheduled-run path. Its receipt names the built revision and tested configuration. A broken report path, missing prerequisite, or lost result refuses promotion rather than looking like successful execution with fewer tests.

Retain the existing sandbox release gate. The CI canary supplies additional evidence for a different path. Install, daemon replacement, and release tagging follow their existing owning procedures, with the new receipt checked before promotion. A rollback selects a previously validated tool release and preserves run provenance.

---

[Contents](README.md) · [Previous](07-ast-and-ci-selection.md) · [Next](09-tooling-and-plan.md)
