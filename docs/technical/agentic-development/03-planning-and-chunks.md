# 3. Continuous planning, scouting, chunks, and stubs

[Contents](README.md) · [Previous](02-evidence.md) · [Next](04-development-workflow.md)

### Choose chunks by what can safely land

A good chunk has one understandable behavioral purpose or one useful foundation, a coherent test boundary, and a safe intermediate state. Related implementation and tests belong together. Small vertical slices are the default. Separate a large mechanical refactor from a behavior change when that makes preservation easier to assess.

Do not split a change merely to lower its risk label or selected test count. Conversely, do not wait for a whole product feature when a safe additive prerequisite can already land. If A is incomplete without B and there is no honest intermediate state, validate and promote them as one atomic unit. A passing final batch does not justify exposing its broken intermediate prefixes as trunk heads.

Before scheduling parallel work, inspect likely collisions in interfaces, schemas, registration tables, fixtures, and resource budgets. Give a shared integration seam a clear owner. Prefer one additive seam change followed by independent consumers to several agents independently rewriting the same central registry. A worker that expands its scope must update its declared footprint and dependencies immediately.

Dependent chunks can develop on an immutable predecessor candidate. If that predecessor changes, descendants become stale and are reprojected and rechecked. They are not counted as integrated while waiting. Limit speculative depth and age using measured rework, rather than building long stacks merely to keep agents busy.

### Scout to retire a particular uncertainty

A scout should answer a bounded question, such as whether rust-analyzer exposes enough dependency information for the supported private-function case. Its handoff belongs in the existing feature's plan record and includes:

- The base revision and relevant canonical constraints.
- The real producer and consumers, including tests that invoke tools or read files indirectly.
- Evidence from a minimal probe, with a deliberately failing case where appropriate.
- The smallest viable interface, alternatives considered, and the important unknowns.
- A proposed chunk boundary and fallback when the assumption fails.

For the symbol selector, a useful scout exercises a direct call, an inter-crate trait call, a re-export, a deleted function, and an unsupported macro case. The result may be “support this narrow class; fall back elsewhere.” That is a useful deliverable. Building an impressive index without proving its refusal behavior is not sufficient.

Bound the scout by the question and an agreed execution budget. If uncertainty remains, record it and narrow the next step or escalate the actual decision. Avoid open-ended research as a prerequisite for every small change.

### Use stubs to coordinate work honestly

| Artifact                                                                                           | May land?                                                                                        | What it proves                                                     |
| -------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------ |
| Test-only fake with explicit contract cases                                                        | Yes, when its own chunk is complete                                                              | A consumer's expectations under that fake; not a real integration. |
| Additive interface with a working old implementation behind it                                     | Yes, with preservation checks and a real consumer                                                | A usable seam for parallel replacement work.                       |
| Isolated unfinished path with explicit unsupported behavior                                        | Only when its disabled/default behavior is tested and current users cannot accidentally reach it | A safe foundation, not completion of the planned capability.       |
| Success-shaped canned reply, permissive authorization stub, empty result standing in for real data | No as implementation evidence                                                                    | It can conceal missing behavior.                                   |
| New acceptance test that currently fails                                                           | Keep with its implementation candidate, or as a non-admitting research artifact                  | A future obligation; it does not justify making trunk red.         |

For a replacement, first route the existing implementation through a narrow interface. Develop the replacement and its consumers against contract fixtures. Run those same contract cases against the real implementation, wire it, then retire the old path. A feature flag alone is insufficient: initialization, registration, background work, and default configuration can affect existing behavior even when a visible route is disabled.

Track foundation, implemented, integrated, and available states as distinct evidence in the feature's existing record. A foundation chunk can complete while the parent capability remains incomplete. Any deferred part stays named and owned. This follows Sharp's [fission and plan-loop design](../../../crates/sharp/docs/branch-semantics.md#the-plan-loop); automatic fission must preserve dependency closure and the intended completion boundary.

Database changes continue to follow the strategy's master-seed policy. This proposal does not introduce an incremental migration framework.

## Backpressure and plan maintenance

The planner owns the whole requested outcome and reconciles each completed chunk against it. New consumer findings, failed probes, and scope drift update the existing feature's criteria, handoff, or dependency edges. A worker cannot silently narrow the parent feature to the easy part it implemented.

Read the canonical documents and current plan before creating work, including archived fixes that may already satisfy a proposed task. Keep the plan as the tracker. Scouting artifacts and contract indexes support it; they do not create another issue or continuation system.

Limit implementation work in progress by available validation capacity and measured repair rates. When validation is saturated, finish or repair pending candidates and scout the next uncertainty instead of creating a growing pile of branches. Reserve capacity for recovery. Increase speculative depth only after measuring ejection costs and the age of pending work.

The scheduler derives temporary integration lanes from the live dependency/interference graph. Product names and directories provide evidence about effects rather than permanent queues. A shared change can join streams; verified independence can split them again.

Expected paths and resources are scheduling envelopes. Discovering a broader footprint tightens coordination immediately. A partial trace that touched less than expected cannot establish independence: the worker may simply not have reached the shared code yet. Reclaim unused scope after completion and verification.

---

[Contents](README.md) · [Previous](02-evidence.md) · [Next](04-development-workflow.md)
