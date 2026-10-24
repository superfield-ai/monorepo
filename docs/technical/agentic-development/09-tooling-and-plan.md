# 9. Tool responsibilities and the existing plan

[Contents](README.md) · [Previous](08-failures-and-recovery.md) · [Next](10-adoption-and-validation.md)

The code review uses branch revision `e94c3061` and the live plan checked on 24 October 2026. Trunk was `2f18289f` when the browser gate and release state were inspected. A merged feature's recorded criteria and handoff inform this proposal; fresh execution is required before relying on an unverified operational claim.

The baseline already includes package selection. [Engineering strategy, “Package-scoped merge runs”](../../engineering-strategy.md#package-scoped-merge-runs), permits selecting changed packages and their reverse dependencies, with conservative fallback. Preserving assurance therefore does not require reverting every ordinary change to a workspace-wide run. It requires preserving that baseline's obligations while validating any further narrowing.

Also, the current `ci` suite is not every test in the repository. The strategy's [coverage account](../../engineering-strategy.md#what-ci-evidence-covers) records excluded tests and modes. Running `CI_FULL=1` means the full configured CI set. It does not erase those coverage gaps.

The following plan snapshot was checked on 24 October 2026:

| Existing feature                                                                        | State when read                            | Consequence for this proposal                                                                                                                                                               |
| --------------------------------------------------------------------------------------- | ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ci-merge-runs-select-by-package-graph`                                                 | Merged                                     | Keep the package graph, trunk-pinned selector, reason records, fallback, and full-run backstop.                                                                                             |
| `ci-selection-verified-and-shown-by-forgectl`                                           | Merged                                     | Keep gate-side recomputation. Extend evidence integrity beyond the claimed package list.                                                                                                    |
| `ci-selection-finds-trunk-in-private-clone`                                             | Merged                                     | The missing-trunk-ref repair is already done. Measure current selection before predicting savings.                                                                                          |
| `ci-merge-runs-select-by-symbol-graph`                                                  | Specced                                    | This is the existing home for AST/symbol selection. Reuse Sharp, run shadow comparisons, and retain its explicit owner approval before activation.                                          |
| `merge-feature-checks-merged-tree`                                                      | Merged                                     | Preserve the guarantee that evidence covers the combined tree. A queue changes how that tree is prepared.                                                                                   |
| `ci-green-survives-docs-only-trunk-merge`                                               | Merged                                     | Preserve the narrow, checked reuse rule and the separate docs run. It is a precedent for justified reuse.                                                                                   |
| `run-ci-refuses-dirty-worktree`                                                         | Merged                                     | Preserve commit-to-files identity; speculative runs need the same property.                                                                                                                 |
| `ci-require-test-evidence`, `ci-report-counts-skips`, `ci-skipped-tests-run-in-ci`      | Merged                                     | Build on nonempty evidence and named skips. Add identity and outcome accounting so counts cannot conceal substitutions.                                                                     |
| `workctl-merges-features-its-agent-reports-incomplete`, `workctl-round-outcomes-honest` | Merged                                     | Retain completion holds, failure feedback, and no-progress handling. The ordinary development flow must actually consume them.                                                              |
| `ci-scheduled-and-tag-triggered-runs`                                                   | Merged                                     | Use the existing scheduler; inspect actual executions separately from feature status.                                                                                                       |
| `ci-run-records-oom-kill-as-infrastructure-failure`                                     | Specced                                    | Preserve interrupted/unknown classification and resource evidence. An OOM classification does not establish that the change is harmless.                                                    |
| `monorepo-ci-under-10-min`                                                              | Merged, with a negative nextest experiment | Its handoff records nextest taking 2,487 seconds versus 1,663 seconds of serial execution, with 29 timeouts and one failure. Do not propose adopting nextest on generic performance claims. |
| `monorepo-ci-rustc-cache-proof`                                                         | Merged                                     | Compilation reuse has evidence. Test-result reuse is a separate assurance problem.                                                                                                          |
| `ci-image-wasm-toolchain-for-browser-tests`                                             | Merged; present on checked trunk           | The 22 cdp browser tests now have a pre-merge CI step on trunk. Do not move their coverage to a nightly lane.                                                                               |

Sources for the table are `forgectl show-plan --json` and `forgectl show-feature <id>`, including criteria, test plans, and handoffs. The browser step was also checked with `git show main:scripts/ci-gates.sh`: it runs after the main Cargo tests with two test threads. These are observations of plan records and code, not newly executed validation of each feature.

## Responsibility boundaries

| Concern                                                               | Owner                            | Enforcement boundary                                                                                         |
| --------------------------------------------------------------------- | -------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| Prompts, step order, role composition                                 | Workflow YAML                    | Declare the procedure using supported schema; do not grant admission authority through prompt text.          |
| Agent execution, bounded attempts, feedback, resumable waits          | workctl                          | Keep outcome, progress, permission, and timeout handling outside the worker.                                 |
| Feature identity, contracts, review requirements, queue and admission | forgectl                         | Validate evidence and completion before moving trunk.                                                        |
| Isolation, capacity, scheduling, result custody, tool canaries        | flowd and owning release tooling | The candidate cannot overwrite authoritative run state or the result collector.                              |
| Composition, structured differences, provenance, dependency analysis  | Sharp                            | Expose demonstrated facts and explicit unknowns; keep behavioral policy in forgectl.                         |
| Check mechanics and selector computation                              | Gate scripts                     | Run under a trusted invocation; their claims are verified outside the candidate.                             |
| Durable identities and links                                          | Existing plan/run storage        | Retain contracts, attempts, candidate premises, receipts, and reconciliation state without a second tracker. |

## Configuration, repository code, and tool implementation

The work falls into four categories. Workflow configuration can change agent behavior immediately; the dynamic scheduling and admission guarantees require deterministic implementation. Repository gate code is a separate category even when a YAML command invokes it.

| Work                                                                                                                    | Category                                                                  | Where it belongs                                                                              | Delivery requirement                                                                                                             |
| ----------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| Scout, implementation, and review instructions; chunk boundaries; honest stub/completion rules                          | Configuration and plan content                                            | `ci/workctl-flows/develop-feature.yaml`, registered role flows, feature criteria and handoffs | Register/approve the changed flow and use the existing plan process.                                                             |
| Feed prior CI failures and blockers into a repair attempt                                                               | Configuration using existing bindings                                     | `{{feature.ci_output}}`, `{{feature.ci_status}}`, and `{{feature.blockers}}` in prompts       | No new placeholder implementation is needed for these fields.                                                                    |
| Structured replies, outcome branches, and fixed step dependencies                                                       | Configuration using existing schema                                       | `expect: json`, `branches`/`default` or scheduled `needs`, and `if`                           | Use a supported flow mode; scheduled and routed forms cannot be mixed arbitrarily.                                               |
| Check commands, current profiles/schedules, global concurrency, images, and caches                                      | Repository/node configuration                                             | `.forgectl.yaml` and the existing flowd policy                                                | Apply trunk-pinned CI configuration through the normal loop; node capability requests still need real grants.                    |
| Concrete acceptance contracts, challenge fixtures, test inventory extraction, test-diff analysis, and report detail     | Repository implementation                                                 | Test suites, `ci/`, and gate scripts                                                          | Implement and validate as ordinary code; changing an image also rebuilds the CI image. A script edit alone need not release ctl. |
| Dynamic dependencies, temporary lane views, batch formation, speculative predecessors, failure splitting, and barriers  | Tool implementation                                                       | forgectl's queue/admission state and scheduling logic, with flowd execution integration       | Extend the tools and their persistent model; ship the installed release before relying on it.                                    |
| Candidate identity, per-member completion, review authority, required test identities, and valid evidence reuse         | Tool implementation plus repository test mechanisms                       | forgectl admission checks and flowd result custody; gate code supplies test mechanics         | A branch cannot authoritatively validate its own claim. This cannot be enforced by a prompt alone.                               |
| Durable event waits, per-step retry/visit limits, general cross-step prompt bindings, and permission-isolated reviewers | Tool implementation where the existing execution surface is insufficient  | workctl, flow model/parser/runtime, and sandbox integration                                   | Add schema and runtime support together, then expose supported policy choices in YAML.                                           |
| Per-resource scheduling, protected result collection, and admission/recovery holds                                      | Tool implementation with operator policy                                  | flowd and forgectl                                                                            | Implement the mechanism first; configuration then selects budgets and permitted behavior.                                        |
| Symbol/facet dependency extraction, analyzer completeness signals, and structural-operation capture                     | Sharp analysis implementation                                             | Reuse and extend Sharp's rust-analyzer/tsserver integrations; selectors consume its output    | The existing symbol-selection feature is the home for this work. Paths/package graphs remain the fallback.                       |
| CI-path release canary                                                                                                  | Release/gate implementation, plus any missing isolation or receipt checks | ctl release tooling and flowd integration                                                     | Existing install/tag checks need to enforce the new receipt; a YAML instruction to run a canary is insufficient.                 |

### What existing YAML can express

The reviewed flow model supports prompt and shell steps, structured responses, conditions, fixed `needs` dependencies, named outputs, and nested registered flows. Run-step options include environment, working directory, timeout, container, capabilities, secrets, and caches; the parser restricts these options to `run:` steps. Flow execution also has existing overall budget and step-count controls.

A nested flow can choose its own registered `vendor` today. Using a different vendor for a review therefore does not inherently require a new per-step vendor field. That is separate from establishing a read-only workspace, separate authority, valid review scope, and a stored verdict that actually blocks admission.

The existing feature interpolation includes CI status, failure text, and blockers. It does not provide arbitrary `{{steps.<id>.output}}` interpolation in worker prompts. Named flow outputs and nested-flow result insertion provide narrower existing mechanisms; add a general binding only if those mechanisms do not meet the actual handoff need.

These claims are grounded in [FlowStep and Flow](../../../ctl/crates/flow-model/src/types.rs), [the YAML parser](../../../ctl/crates/flow/src/parse.rs), [feature interpolation](../../../ctl/workctl/src/governance.rs), and [nested flow execution](../../../ctl/docs/architecture.md#nested-flow-execution). The current [development flow](../../../ci/workctl-flows/develop-feature.yaml) uses only a small part of that surface.

### What YAML cannot supply

A fixed `needs` graph inside one workflow is different from the live graph of independently evolving features and batches. Adding more steps cannot create the persistent queue, candidate reconstruction, dependency invalidation, crash reconciliation, or conditional reuse proofs described in [chapter 6](06-integration-and-admission.md).

Likewise, asking a reviewer to avoid editing files is advisory until permissions enforce it. Asking an agent to preserve tests does not prevent it from weakening them. Calling a shell script from YAML moves the procedure into code; its correctness and authority still need implementation and validation. A queue implemented as one large shell script would still be tool development, with the same durability and evidence obligations.

### Smallest useful rollout

First improve the existing flow configuration: bind feedback, make chunk and completion boundaries explicit, use structured outcomes where the harness consumes them, and add advisory challenge/review work. Keep the existing merge gate during this stage.

In parallel, build the repository's concrete contract witnesses and test-change reporting. These are useful before the scheduler exists. Then implement the ctl admission/queue substrate against the existing package graph and conservative fallback. The Sharp symbol graph can develop in shadow alongside it; full AST precision is not a prerequisite for starting the queue, and narrower independence claims wait for their evidence.

Most new scheduling and assurance behavior is tool engineering. Most choices about how agents perform a task, what they are told, and which supported procedure they follow are configuration. After the mechanisms exist, batch-size policy, wait budgets, and other supported knobs should be configurable without another binary release.

ctl changes take effect through its owning release/install process. The workflow continues to use the installed `forgectl`, `workctl`, and `flowd` on `PATH`, with the required daemon replacement; a binary built in a feature checkout does not drive the live loop.

## Proposed capabilities and acceptance boundaries

These are proposed scopes to reconcile with the live plan before filing implementation work. Existing features in the table above remain the home for their work.

| Capability                       | Minimum acceptance evidence                                                                                                                                      |
| -------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Retained capability contracts    | A resolution that erases a previously accepted feature is refused even if its worker's new tests pass.                                                           |
| Test inventory and change review | Deleting a test and adding a trivial substitute cannot hide the loss through unchanged aggregate counts.                                                         |
| Runner-owned results             | A forged branch report, substituted collector, or omitted required test cannot produce admissible evidence.                                                      |
| Independent verdicts             | Same-author approval and malformed verdicts cannot become automatic passes; relevant candidate changes invalidate review.                                        |
| Dynamic batch queue              | A failed pending batch leaves trunk unchanged; dependency-valid splits can proceed; only affected descendants are invalidated; final promotion evidence matches. |
| Durable promotion                | Crash injection before and after compare-and-swap reconciles to exactly one admission and correct completion state.                                              |
| Resumable waits and feedback     | Restart resumes pending work; a failed check's identity and assertion reach the next attempt without an identical unproductive CI run.                           |
| Diagnostic registry              | Every failure attempt remains recorded; registry updates cannot silently waive a required contract.                                                              |
| Harness release canary           | Candidate execution catches a report-path failure and cannot disturb installed live runs.                                                                        |
| Cost and capacity telemetry      | Queue timestamps, CPU, memory, agent/review cost, and unknown outcomes are attributable to candidate and run.                                                    |

The symbol-selection capability belongs to `ci-merge-runs-select-by-symbol-graph`, with the clarifications in [chapter 7](07-ast-and-ci-selection.md). OOM classification belongs to `ci-run-records-oom-kill-as-infrastructure-failure`. Use the existing scheduler and release gates before adding equivalent mechanisms.

The versioned live graph, edge reasons, dynamic lane views, batch membership, and failure-split lineage belong in deterministic queue state. Profiles choose execution recipes; the trusted dependency model derives scheduling relationships from current pending changes. Resource caps bind stable execution resources rather than temporary lane IDs. Graph-derivation work should reuse the package graph and the existing symbol-selection feature, with its activation boundary made explicit in the spec.

A candidate that changes CI, the selector, the collector, or admission policy must be checked by the previously trusted machinery. The replacement may run in shadow; activation needs the intended authority and its own evidence. This closes a different gap from recomputing a claimed package list, which by itself does not prove those tests executed.

---

[Contents](README.md) · [Previous](08-failures-and-recovery.md) · [Next](10-adoption-and-validation.md)
