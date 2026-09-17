# Groups, priority and scheduling

Decision: adopt the separation proposed in `grouping-vs-scheduling.md` after the MVP, with explicit feature priority and explicit dependency/barrier semantics. Group edits must eventually change presentation only.

## Concrete model

- `Feature.dependencies` determines hard readiness. It is never bypassed by a priority bump.
- `Feature.priority_rank` is an explicit signed integer, default 0, lower first. Break ties by stable feature ID. Allocate gaps for ordinary moves; renumber only through an explicit plan mutation. Keep the current risk field as risk, not implicit scheduling priority.
- Groups are many-to-many semantic collections with optional display ordering and nesting. A feature is scheduled once regardless of membership count.
- Resource/exclusion keys and conservative declared touchpoints determine speculative concurrency; neither comes from semantic membership. A priority bump changes order, not exclusion rules. Unknown touchpoints do not earn a speculative parallel slot.
- Milestone barriers express 'phase B waits for these completions' without pretending a semantic group is a dependency. A barrier contains an explicit frozen prerequisite set and an all-complete condition. Dependents reference it as a scheduling object. Membership changes elsewhere do not mutate it.

Selection order is: filter unsatisfied dependencies/barriers and foreign live claims; order by explicit bump then rank then feature ID; choose the primary; add compatible speculative candidates subject to capacity and exclusions. If multiple features are bumped, exclusions still apply to the whole wave. Dependencies control eligibility; priority only chooses among eligible work. Keep an explain command showing each skip and ordering input.

## Completion rules and nesting

Retain `AllChildrenDone`, `AnyChildDone` and `NOfM` for display rollups only. Count distinct descendant feature IDs so multi-membership cannot double-count completion. Define empty groups explicitly: All is vacuously complete; Any is incomplete; NOfM requires a validated threshold. Keep group nesting and reject containment cycles. Memoize rollups by group/version if needed; no scheduler should invoke them to infer readiness.

Remove `Group.depends_on` from the new semantic group type. Convert all-complete phase dependencies into explicit barriers during migration. For any/N-of-M scheduling semantics in legacy plans, preserve them in a named legacy barrier until the operator chooses their intended replacement. Never silently translate an any-complete gate into an all-complete gate.

## Migration without priority loss

Run a read-only migration preview against a specific plan commit. Use the actual legacy selector to enumerate ordering, dependency/group gates, concurrency restrictions, bumps and ambiguous memberships. Do not infer order by sorting group names in a standalone converter: the current selector is the behavior to preserve.

Assign explicit ranks reproducing the legacy total tie-break order. Materialize group scheduling constraints as barriers and execution constraints, retaining semantic membership separately. Multiple-parent plans with nondeterministic old behavior require a diagnostic and an explicit chosen resolution in the migration document; there is no unique behavior to preserve. Produce old/new ready-set, order and batch comparisons for current and simulated dependency-completion states. Require explicit acknowledgment of any changed behavior before applying that migration.

Write versioned entity files in one plan mutation/commit with migration metadata and source commit. Older binaries may inspect under existing forward-read rules but must not rewrite or schedule unknown semantics. Recover through the plan's Git history; reverting requires compatible readers and reconciliation of live claims, not blindly checking out an old snapshot over active work.

## Acceptance and sequencing

Property tests: renaming/reordering/reparenting semantic groups never changes feature selection; duplicate membership never duplicates dispatch; bumps never bypass dependencies or exclusions; group and feature DAG cycles are separately rejected. Replay representative legacy plans and completion sequences through both selectors. Keep migration fixtures for ambiguous parents, nested barriers, partial completion and concurrent plan edits.

This is a deliberate post-MVP schema change, not a prerequisite for flowd v2. Any independently confirmed nondeterministic selection bug should be repaired in the current model without waiting for this redesign. This review does not itself establish that every historical bug described in the proposal still exists.

Source: [grouping proposal and its five questions](../../technical/grouping-vs-scheduling.md#open-questions).
