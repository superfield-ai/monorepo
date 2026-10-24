# 1. Proposal and operating guarantees

[Contents](README.md) · [Next](02-evidence.md)

Build a continuous loop in which agents scout, plan, develop, and review small changes while a deterministic admission process validates their composition before advancing trunk. Increase throughput by eliminating unnecessary work, predicting interference, and reusing valid evidence. Accepted behavior remains a continuing obligation after its implementing agent finishes.

This is a draft proposal for the owner, dated 24 October 2026, under feature `superfield-agentic-development-paradigm-report`. The [engineering strategy](../../engineering-strategy.md) remains the plan of record. Adoption requires recording the affected decisions there and the implementation criteria in the existing forgectl plan.

## Why change the workflow

The measured day contained 134 CI runs for 45 features, using 35.1 lane hours. Fifty green runs were followed by another run after a trunk catch-up merge, consuming 17.8 hours. These are historical observations, and the 17.8 hours is an upper bound on avoidable work. Some reruns validated real interactions. [Chapter 2](02-evidence.md) preserves the measurements and their limitations.

The current caught-up-tree rule addresses a real failure: two branches can pass independently and break trunk together. Dynamic integration lanes emerge from pending changes and their live dependency graph, preparing and validating batches while workers continue. Unrelated lanes progress independently; shared dependencies create explicit ordering between them. Dependency analysis can reduce checks only where the omitted checks have a defensible reason to remain valid.

Throughput alone is insufficient. A later agent can erase a delivered feature, remove its assertion, or alter a fixture so the regression disappears from CI. The workflow therefore needs lasting behavioral contracts and independent review of changes to tests and admission policy.

## Admission guarantees

| Guarantee            | What the harness must establish                                                                                       |
| -------------------- | --------------------------------------------------------------------------------------------------------------------- |
| Candidate identity   | The admitted commit and its contents match the composition that was validated.                                        |
| Required coverage    | Every required check has a passing execution or justified reusable evidence; missing outcomes remain unknown.         |
| Behavioral retention | Previously accepted capabilities remain supported unless their replacement or retirement was authorized.              |
| Independent judgment | Implementation cannot approve its own reduction of acceptance obligations or substitute its own authoritative result. |
| Honest completion    | Foundations, implementations, real integrations, and available capabilities carry distinct evidence.                  |
| Durable promotion    | A crash or retry cannot admit twice, lose the identity of an admission, or close an unlanded feature.                 |

These are proposed enforceable properties of declared evidence. Neither a full suite nor an AST proves that every defect is absent. Stronger authority separation is necessary before evidence can be called protected; today's same-user flowd deployment remains advisory.

## Design choices

| Choice                                                             | Reason                                                                                                                                                               |
| ------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Validate required behavior before admission                        | Other agents need a usable base throughout development.                                                                                                              |
| Keep all retry outcomes                                            | A passing retry can conceal a newly introduced race or test-order dependency.                                                                                        |
| Skip a suspected flake only under an open audit                    | The audit grades it on unchanged code, warns on every run, and logs each admission the skip let through for recheck; frequency alone cannot authorize lost coverage. |
| Treat invalid review as unknown                                    | A malformed verdict or an incomplete checklist cannot create approval.                                                                                               |
| Hold affected promotion on a credible unexplained trunk regression | Contain the affected scopes; use a global hold while impact is unknown.                                                                                              |
| Reuse checks only when their inputs and conditions justify reuse   | Worktree evidence does not automatically cover a different speculative composition.                                                                                  |
| Keep full audits and runtime observation                           | They discover coverage gaps and escaped defects; they do not replace required admission checks.                                                                      |

## How work flows

Pending batches live outside trunk. A failing batch is split and diagnosed before promotion; only a validated composition advances trunk. Lane membership is computed from current work and changes as dependencies evolve. Batch size, speculative depth, logical lanes, and physical CI slots are separate controls.

A bounded scout retires an uncertainty. A planner turns the result into small changes with acceptance contracts and retained obligations. Workers implement those changes in isolation. The harness derives the live dependency graph and its temporary lanes, forms pending batches, composes immutable candidates, runs required checks, collects independent review, and atomically advances trunk when all admission conditions match. Findings and merges wake the relevant planner without a fleet-wide synchronization barrier.

The principal speed improvements are fewer stale candidates, smaller safe chunks, targeted checks with conservative fallback, complete failure feedback, and less repeated discovery. The first implementation keeps the existing three-run capacity limit. Agent counts and speculative depth follow measured waiting, contention, and rework rather than a fixed expansion target.

---

[Contents](README.md) · [Next](02-evidence.md)
