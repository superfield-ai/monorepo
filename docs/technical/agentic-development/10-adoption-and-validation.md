# 10. Adoption, measurements, and validation

[Contents](README.md) · [Previous](09-tooling-and-plan.md) · [Next](11-prior-art.md)

## Adversarial findings on this proposal

An adversarial pass on 24 October 2026 read the chapters against the measured day, the installed ctl 0.14.1, and the live plan. It found eight weaknesses. The phased plan below is ordered by them.

1. **The central claim is unproven.** "Agents are not the bottleneck" rests on A = 49 minutes, a derived number. Agent time before the first commit, queue wait, token cost, and CPU time were never logged. The ordering of the whole proposal depends on that gap.
2. **The simple fix is buried under the ambitious one.** The measured problem is stale greens under serial merges. A plain serial speculative queue, trunk plus the queue ahead plus the branch, removes it with no dependency graph. [Chapter 6](06-integration-and-admission.md) leads with dynamic lanes derived from an interference graph that [chapter 7](07-ast-and-ci-selection.md) admits Sharp does not have yet. At 2.5 merges an hour, lanes and batching are not binding.
3. **Evidence carry-forward would have carried almost nothing.** [Chapter 2](02-evidence.md) shows 40 of 50 stale cases touched `ci/`, `scripts/`, the lockfile, or `tests/`. Those are global barriers under the rule in chapter 7. A queue makes staleness moot in any case. The rule stays specified, and it is deprioritised.
4. **The flake audit opened a coverage hole on one event.** As first written, a single mixed outcome skipped the test for every candidate. [Chapter 8](08-failures-and-recovery.md) now requires a floor: the test passed on trunk's last admission, and the grading run confirms the flake before the skip takes effect.
5. **Retention contracts have no mechanism.** [Chapter 5](05-assurance-and-retention.md) names a "contract index" with no file, format, or owner. The cheap first form is a test inventory diff and weakened-assertion flags as repository scripts.
6. **The independent reviewer cannot be independent today.** No read-only checkout exists. The advisory form in phase A is still worth having: it breaks self-review.
7. **The nightly backstop has never run.** `forgectl show-plan` reports `nightly-full: no run yet`. Package-scoped merges landed for a day with no backstop evidence. flowd is lazy-spawned, so nothing is alive at 03:00.
8. **The proposal filed no features.** The plan is the tracker. The phases below are written as features.

## Phase A: the flow YAML and operations, with workctl 0.14.1

Everything here is a change to `ci/workctl-flows/develop-feature.yaml` or to how the coordinator runs the loop. Nothing needs a ctl release.

| Change                               | What and why                                                                                                                                                                                                                                               |
| ------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Bind CI feedback into the prompt     | The flow never references `{{feature.ci_output}}`, `{{feature.ci_status}}`, or `{{feature.blockers}}`. The failure digest (`ctl/workctl/src/ci_digest.rs`) renders only through that placeholder. A fix round today rediscovers the failure from scratch.  |
| A `run:` precheck step that branches | A run step can branch on `.success == false` (`ctl/crates/flow/src/parse.rs`, `a_run_step_may_branch_on_its_outcome`). Build, then `run: bash scripts/ci-gates.sh fast`, then a fix prompt on failure. Catches the cheap-gate reds before a 23-minute run. |
| Targeted tests before `fast`         | The worker runs `bash ci/select-packages.sh` and `cargo test -p` on each selected package. The feature's own test failures are the largest triaged red bucket: 16 runs, 3.1 lane hours.                                                                    |
| An advisory review step              | A second prompt step with `expect: json`, a different registered vendor through a nested flow, branching on `.pass`. It writes findings to an untracked file the fix step reads. It shares the worktree, so it is advisory. It still breaks self-review.   |
| Declare `output: report`             | A `{"done": true, "unmet": []}` report lets the existing merge hold in `workctl/src/merge_gate.rs` fire, and gives the coordinator a structured answer.                                                                                                    |
| Run `nightly-full` by hand once      | Then file the flowd-at-03:00 defect in `consumer-findings`.                                                                                                                                                                                                |
| Operations                           | Hold work in progress at 4. Merge short lanes first. Log enqueue time and commit time in the coordinator loop, so phase B is ordered by measurement.                                                                                                       |

## Phase B: tooling, biggest payoff first

| Order | Item                                                                                                                                    | Payoff                                                                          | Complexity    | Position                                                               |
| ----- | --------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------- | ------------- | ---------------------------------------------------------------------- |
| 1     | Measurement: enqueue time, `cpu_time_usec`, token cost per feature                                                                      | Decides everything below                                                        | Low           | Every number in the model is assumed where it matters                  |
| 2     | Serial speculative merge queue in forgectl: queue-add, test trunk + ahead + branch, compare-and-swap fast-forward, crash reconciliation | Removes the 47 percent stale term; runs per feature from about 2.6 to about 1.3 | High, bounded | No graph, no batching, singleton candidates only                       |
| 3     | ctl release canary before install                                                                                                       | Avoids 93-minute lane outages                                                   | Low           | Cheap, and already an incident                                         |
| 4     | Infrastructure failure classes with one auto-rerun, plus per-check outcomes in the report                                               | 13 of 36 reds; prerequisite for items 5 and 9                                   | Medium        | `ci-run-records-oom-kill-as-infrastructure-failure` is already specced |
| 5     | Flake audit record, recheck log, skip gate reading audits, banner                                                                       | 6 reds plus latency; honest coverage                                            | Medium        | With the floor from finding 4                                          |
| 6     | workctl: `{{steps.<id>.output}}`, `max_visits`, event wait on the CI result                                                             | Deterministic fix rounds, a real review step                                    | Medium        | Phase A's file-based workaround stops being needed                     |
| 7     | Reviewer with a read-only checkout and a stored verdict that blocks merge                                                               | Quality, not speed                                                              | Medium        | Measure what it catches before widening                                |
| 8     | Test inventory diff and weakened-assertion flags as repository scripts                                                                  | Retention, cheap form                                                           | Low to medium | Repository code, no ctl release                                        |
| 9     | Per-check fingerprints and evidence carry-forward                                                                                       | Small after the queue                                                           | High          | Keep the docs-only rule alone until then                               |
| 10    | Dynamic lanes, batching, symbol-graph selection                                                                                         | Not binding at 2.5 merges an hour                                               | Very high     | Needs the specced symbol-graph feature and shadow evidence first       |

The staged table below is the longer horizon the chapters describe. The phases above are what to do first within it.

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
| A flake audit passes its expiry date                                                 | The gate fails until the test is repaired or the skip is renewed with a fresh grade.           |
| A logged admission broke the skipped test while the audit was open                   | Closing the audit reruns the test on that commit and opens the recovery path.                  |
| An admission whose selection never reached the skipped test lands during the audit   | It is not logged and never rechecked.                                                          |
| The skipped test is retired instead of repaired                                      | The recheck log closes without reruns.                                                         |
| Trunk advances by a change to a library the feature's tests depend on                | That check's fingerprint changes; it reruns on the new candidate, and unrelated checks carry.  |
| Trunk advances by a lockfile, toolchain, image, or selector change                   | No result carries; the full required set reruns.                                               |
| The catch-up merge resolves a conflict, or the branch commits after its green        | No result carries; the full required set reruns.                                               |
| The closure cannot be computed for a check                                           | The decision is unknown; the full required set reruns.                                         |
| A shadow sample finds a reused check failing on the new candidate                    | The miss is recorded and reuse for that input class is disabled until the closure is fixed.    |
| A stub returns success without implementing the promised operation                   | Real integration/acceptance fails; the parent feature cannot close.                            |
| A full audit discovers a regression after admission                                  | Normal promotion is held; recovery is validated and any lost capability is visible.            |

Dynamic scheduling defeat cases must show that two independent changes within one crate can run concurrently; a new shared effect joins previously separate streams and invalidates affected evidence; removing a verified unnecessary edge restores concurrency; and an A–B–C interference chain does not unnecessarily serialize independent A and C. In-flight candidates must keep their immutable identities across every graph revision.

Additional batch and lane defeat cases must show that: a failed three-member batch never moves trunk before a passing subset is admitted; a failure in one lane does not stall a proven unrelated lane; a shared-library change orders all affected consumer lanes; a policy barrier invalidates every affected descendant; a lost CAS recomposes independent lane results with valid reuse or new checks; and passing checks from a larger batch cannot automatically authorize a changed subset. An A/B interaction failure must be recorded as such rather than mislabeling one member as individually broken.

These are proposed checks for the workflow implementation, not experiments executed by this document. The principal remaining uncertainties are how complete a practical symbol dependency graph can be, how much review catches beyond retained tests, and whether the saved reruns outweigh analysis and speculation costs. Those uncertainties can be measured while the current admission requirements remain in force.

## Capacity model for evaluation

Measure average lane-minutes consumed per admitted change, including invalidated and failed attempts. With `L` usable slots and `m` measured lane-minutes per change, the idealized capacity ceiling is `60 * L / m` changes per hour. Actual throughput is lower when dependencies, contention, arrivals, or review constrain it. Do not add median gate times as if they were mean service demand.

Record full lifecycle timestamps: need ready, scout complete, implementation start, candidate ready, enqueued, execution start, verdict, and admission. This exposes waiting previously hidden before a commit or sync. Track successful retained outcomes as well as completed plan items, so a fast foundation does not count as a delivered parent capability.

## Decisions needed for adoption

| Decision                                            | Proposed direction                                                                                                                                                   | Where the adopted rule belongs                             |
| --------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------- |
| What may advance trunk                              | Matching candidate evidence, retained contracts, and valid independent review                                                                                        | Engineering strategy, CI evidence and roles                |
| Whether retry or quarantine can reduce coverage     | Only under an open flake audit with a repair feature, an expiry, a warning on every run, and a recheck log of affected admissions                                    | Engineering strategy, rules that keep the loop honest      |
| How candidate trees replace caught-up branch checks | Derive lanes from live work; validate pending batches and split before admission; use conditional reuse and atomic promotion                                         | Engineering strategy, merge protocol                       |
| When a green survives a trunk advance               | Per check, when its trusted input fingerprint is unchanged and every precondition holds; otherwise rerun, and fail closed on unknown. Generalises the docs-only rule | Engineering strategy, "What CI evidence covers"            |
| When symbol selection may gate                      | Existing feature's shadow report and owner approval, limited to supported cases with fallback                                                                        | Existing symbol-selection feature and engineering strategy |
| What happens on suspect trunk                       | Hold affected lanes, globally while scope is unknown, and validate recovery                                                                                          | Engineering strategy, recovery policy                      |
| Who can alter contracts or review policy            | Reuse existing authorization; implementation cannot grant its own exception                                                                                          | Engineering strategy, roles and capabilities               |
| Harness release evidence                            | Preserve sandbox checks and add isolated CI-path canary evidence                                                                                                     | ctl release canon and engineering strategy                 |

The proposed runtime schemas and command names require implementation design; the document does not assume that they already exist. Roll out each enforcement mechanism with its defeat cases, preserve the current gate during transition, and record operational evidence before relaxing redundant work.

---

[Contents](README.md) · [Previous](09-tooling-and-plan.md) · [Next](11-prior-art.md)
