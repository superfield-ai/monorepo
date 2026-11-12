# Grouping vs. scheduling: separating labels from the merge queue

This remains a post-MVP design. Its sequencing and migration constraints are
summarized in the [Astra implementation status](../architecture-status.md);
semantic group membership must not be used as an implicit execution barrier.

**Status:** proposal, for review. Nothing here is implemented.

## Summary

`Group` currently carries three unrelated concerns at once: how a human organizes
work, which features may run concurrently, and what order things merge in. The
proposal is to pull those apart into three independent axes, and in doing so let
a feature belong to many groups — which makes a group and a label the same thing,
with ordering as an optional property of membership rather than a separate
concept.

This is deliberately *not* "add labels alongside groups". Two overlapping
organizational primitives is the outcome to avoid.

## The three axes

| Axis | Question it answers | Should be |
|---|---|---|
| **Semantic grouping** | "What do we call this set of work?" | Many-to-many membership, optionally ordered *within* each group. No scheduling meaning whatsoever. |
| **Task grouping** | "What may run concurrently? What batches together?" | An execution concern, derived where possible, declared where not. |
| **Merge ordering** | "What must land before what?" | The dependency DAG over features, and nothing else. |

The important claim is that the ordering in axis 1 and the ordering in axis 3
are **different orderings over the same set**, and neither implies the other. A
human may want a group's members listed by importance, by narrative, or by
whatever reading order makes the plan legible. That order is not a statement
about the merge queue. Conversely the merge queue's order is mechanical — it
falls out of declared dependencies — and is not a statement about what matters.

Today these are the same list, so you cannot express one without asserting the
other.

## How the three are currently fused

All line references verified against trunk at the time of writing.

**Semantic identity drives merge priority.** `plan_score`
(`crates/core/src/dag.rs:266-284`) computes a feature's queue priority as
`group_order * 10 + risk`, where `group_order` is the position of its group in
`sorted_leaf_group_ids` — which sorts group ids *lexicographically*
(`dag.rs:48-56`). Two consequences: plan order is encoded in group **names**
(hence `g01-`, `g02-` naming conventions), and renaming a group silently
reorders the merge queue.

**Membership order is execution order.** `select_batch` (`dag.rs:312-374`) walks
groups in sorted-id order and picks the first eligible feature in each group's
`children` vector. So the position of a feature in `children` is a hard
scheduling input, not a display preference. There is currently no way to reorder
a group for readability without changing what runs next.

**Single-parent is assumed but not enforced.** `direct_parent` (`dag.rs:34-37`)
is `groups.values().find(...)` over a `HashMap`. `group-add-feature`
(`src/lib.rs:764-776`) dedupes only within the target group, so
`group-add-feature g1 f1; group-add-feature g2 f1` succeeds today. When it does,
`find` returns an arbitrary one of the two and — because `HashMap` iteration
order is randomized per process — the answer can differ between runs. This
affects `ready_features`, `select_batch`'s speculative filter, `bump_to_soonest`,
and `group_position`. `audit_features` (`dag.rs:452-455`) only checks membership
in *at least* one group, so the audit does not catch it either.

This is a latent bug in the current design, independent of whether we adopt
anything below.

**Execution concerns live on the semantic container.** `Group`
(`crates/core/src/types.rs:89-101`) held `name`/`goal` (semantic) next to a
parallel flag, a serialization reason and a list of named parallel groups
(execution). The named parallel group was a second grouping type, and the
per-feature parallel group name was a third spelling of the same idea.

Update, 12 November 2026: all of these, and the per-feature parallel-safe
flag, were removed at plan format 6 by owner decision
([decisions.md](../decisions.md), 12 November 2026). Every feature is
presumed parallel safe, `depends_on` is the only ordering, and forgectl
stores and reports touchpoints while integrators enforce a file policy.

**The docs already contradict themselves.** `architecture.md:12` describes
groups as "semantic human-readable groupings"; `architecture.md:38` says order
"comes from the dependency DAG plus group plan order". Both are accurate
descriptions of the code, which is the problem.

## Proposal

### 1. Group membership becomes many-to-many

Drop the implicit single-parent assumption rather than enforcing it. A feature
may appear in any number of groups; a group with no ordering and no completion
rule is exactly a label. Ordering stays where it already lives — on the group's
`children` list — which is the right place, since it lets one feature sit at a
different position in each group it belongs to.

`Vec<GroupChild>` is adequate. If reorder churn in the git-tracked ledger becomes
a problem, the standard fix is fractional indexing (Jira ships this as LexoRank):
a sort key on the membership so moving one entry is a single-line diff instead of
a renumber. Not needed on day one.

### 2. Merge order stops depending on group identity

`plan_score`'s dependence on lexicographic group id is the load-bearing piece to
remove. Queue position should come from the dependency DAG plus an explicit
priority on the feature, not from what its group is called. What replaces it is
the main open question below.

### 3. Task grouping becomes explicit

The group parallel flag, its serialization reason, its named parallel groups
and the per-feature parallel group name were one concept spread across three
types. Whatever shape it takes, it should not be a field on the semantic
container — otherwise multi-membership immediately raises "which group's
parallel flag wins?", which is the same class of question this proposal exists
to eliminate. (Resolved 12 November 2026 by removing all of them; see the
update above.)

### 4. Prior art worth stealing from

Jira keeps three axes deliberately independent: components/labels (facets,
many-to-many), rank (user-assigned order within a view), and blocks/is-blocked-by
(real dependency links). Nothing about a label implies anything about a blocker.
Linear and Trello follow the same split. The general shape — one item, many
categories, categories possibly nested — is a *polyhierarchy*; SKOS's
`skos:broader` is the standard encoding and explicitly permits multiple parents.

Note what is **not** applicable: build systems (Make `.PHONY`, Bazel
`filegroup`) make a group *be* a dependency aggregate, where depending on the
group means depending on every member. That collapses axes 1 and 3 on purpose.
It is the right model for a build graph and the wrong one here.

## Open questions

1. **Where does plan priority come from once group order is gone?** Options: an
   explicit integer/rank on `Feature`; ordering within a single designated
   "roadmap" group; or nothing at all, letting risk and dependency depth decide.
   This is the biggest unresolved piece — group ordering is currently doing real
   work and something has to do it instead.

2. **What happens to `CompletionRule`?** `AllChildrenDone`/`AnyChildDone`/`NOfM`
   (`types.rs:74-79`) is reasonable as a *rollup for display* ("is this milestone
   done?"). It becomes questionable as a scheduling input via `group_blocked`
   (`dag.rs:81-91`) once membership is many-to-many. Proposal: keep it, demote it
   to reporting.

3. **Does `Group.depends_on` survive?** If groups are semantic, a dependency
   between two labels is hard to justify — it likely wants to desugar into
   feature-level dependencies. But it is currently the only way to express
   "phase 2 waits on phase 1" without enumerating pairs, so removing it needs a
   replacement.

4. **Does group nesting survive?** Nesting is orthogonal to multi-membership and
   could stay. If it does, `has_group_containment_cycle` (`dag.rs:117-136`)
   already handles general graphs and needs no change.

5. **Migration.** Existing ledgers encode plan order in group names. Whatever
   replaces axis 3 needs a mechanical translation from the current naming
   convention, or existing plans silently reorder on upgrade.

## Non-goals

- Adding a `tags: Vec<String>` field to `Feature`. That is the two-primitive
  outcome this proposal rejects.
- Changing the dependency DAG's semantics. Feature `dependencies` already mean
  the right thing.
