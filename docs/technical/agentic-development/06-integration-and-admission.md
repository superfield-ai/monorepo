# 6. Dynamic lanes, pending batches, and atomic admission

[Contents](README.md) · [Previous](05-assurance-and-retention.md) · [Next](07-ast-and-ci-selection.md)

Integration lanes emerge from the live graph of pending changes and their dependencies. Their membership and number change as work arrives, evolves, and lands. Each lane forms pending batches, validates them away from trunk, and promotes only an admitted composition. A failed batch is split while pending. The failed candidate never advances trunk; independently admitted changes from other lanes may still do so.

## What we take from Mergify

[Mergify's batching](https://docs.mergify.com/merge-queue/batches/) validates temporary candidates before merge and splits failures while they remain queued. Dependent speculative checks are invalidated when their premise fails. Its [parallel queue mode](https://docs.mergify.com/merge-queue/queue-modes/) orders overlapping scopes while unrelated scopes proceed independently. These are useful mechanisms to implement in forgectl's own workflow.

## Lanes, batches, speculation, and workers are separate controls

| Control           | Meaning in this proposal                                                                        |
| ----------------- | ----------------------------------------------------------------------------------------------- |
| Logical lane      | A temporary scheduling view of dependency and interference relationships among pending changes. |
| Batch size        | How many compatible pending changes share one candidate and validation run.                     |
| Speculative depth | How many batches can be checked ahead of their unresolved predecessors.                         |
| CI profile        | The command and execution environment needed to check a candidate, such as docs or ctl.         |
| Execution slot    | Physical capacity used by one run; all lanes share the existing global cap of three.            |

The scheduler derives concurrent streams from pending work; it does not assign every feature to a permanent Platform, Melt, Wham, or directory queue. A slow change holds its actual dependents. Independent changes can progress even when they live in the same crate, and changes in different products coordinate when they share an affected contract or resource.

CI profiles still choose execution recipes. Stable package identities, contract IDs, and resource names remain inputs to analysis. They do not prescribe a fixed set of lanes or permanent lane membership. [Chapter 7](07-ast-and-ci-selection.md) covers the analysis and its limitations.

## Build the live scheduling graph

Represent each pending change once. Attach its plan dependencies, declared and observed effects, retained contracts, required checks, and uncertainty. Compute semantic dependencies and potential interference against other pending work using the trusted package graph first, then finer analysis within supported cases.

Shared reads of unchanged code do not create a dependency by themselves. A write that can invalidate another change's assumptions or check inputs does. Different file paths do not establish independence. Unsupported or unknown effects widen the relationship conservatively; an unplaceable change becomes a global barrier.

Keep mandatory prerequisite edges separate from potential interference. When conflicting changes need an order, select a reproducible order consistent with prerequisites and plan policy, and validate that composition. A scheduling edge expresses an order to check, not proof that the two intended behaviors can coexist. A prerequisite cycle requires a coherent atomic batch or a planning repair; the scheduler cannot resolve it by arbitrary ordering.

The graph is the scheduling authority. Lanes are temporary views of the parallel streams it permits, and batch formation is a scheduling choice over that graph. Do not serialize an entire connected component: A may interfere with B and B with C while A and C can still validate concurrently. Use the actual edges and supported independence evidence to find available work.

This follows the direction of Sharp's [dynamic-phase and live-frontier design](../../../crates/sharp/docs/branch-semantics.md#dynamic-phases), which is explicitly a design target. Its structural-footprint model informs scheduling; behavioral admission still requires the evidence defined in this proposal.

## Create, join, and split lanes as work changes

| Event                                                                            | Scheduling response                                                                            |
| -------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| A new change has no relevant dependence on pending work                          | Admit a new concurrent stream, subject to physical capacity.                                   |
| Two changes can invalidate one another                                           | Add an ordering or composition relationship with the reason recorded.                          |
| A change spans previously independent work                                       | Represent it once with all required predecessors; it joins those streams for that integration. |
| A worker expands its effects or a new dependency is found                        | Tighten ordering immediately and invalidate affected speculative premises.                     |
| Completed analysis establishes that an earlier conservative edge was unnecessary | Remove it and permit independent streams, preserving the completeness argument.                |
| A change lands, parks, or leaves a failed batch                                  | Recompute available streams and dependency-valid batches from the remaining graph.             |
| Impact cannot be bounded                                                         | Widen ordering, potentially to a global barrier.                                               |

For example, changes A and B may work independently on two functions in one crate. C later changes an interface both depend on; C introduces the required composition and ordering edges across both streams. Once C lands, later changes can proceed independently again if their effects permit it. The crate never needed a permanent lane.

```mermaid
flowchart LR
    A[Change A: function f] --> C[Change C: shared interface]
    B[Change B: function g] --> C
    C --> D[Change D: independent f work]
    C --> E[Change E: independent g work]
```

A and B can validate concurrently, C joins their prerequisites, and D and E can run concurrently after C. The diagram shows prerequisite relationships for this example; a real interference graph can also admit concurrent work between nonadjacent nodes.

Version the graph and the derivation of each edge. Candidate and batch identities stay immutable while they execute. If the graph changes, preserve an in-flight result only when its recorded premises remain valid; otherwise cancel or finish it as obsolete and prepare a new candidate. Never move a running candidate to a different lane and silently retain its old approval.

Declared effects remain the scheduling envelope during implementation. Observing less work halfway through does not prove that the worker will never touch the rest. Widen immediately on new effects; narrow only after complete, supported analysis or completion establishes the unused breadth.

## Choose batches from the graph

Batch compatible pending work when it reduces shared check or setup cost and respects dependencies, review boundaries, and maximum wait. Identical preset scope labels are not a batch prerequisite. Required evidence covers the union of members' effects and their interactions, even when those members came from different temporary streams. An inseparable stack stays one atomic unit with all its dependencies.

Lane names are explanatory labels in telemetry, not durable authorities. Persist the graph version, edge reasons, batch membership, and candidate identity so scheduling can be reconstructed without relying on a mutable lane label.

## Form batches before admission

For admitted trunk `T`, a pending batch can contain several changes:

```text
batch K1 = [A, B, C]
candidate C1 = compose(T, A, B, C)       # private candidate; trunk is still T

batch K2 = [D, E]
candidate C2 = compose(C1, D, E)         # speculative successor with a recorded dependency on C1
```

Run the required checks and retained acceptance cases on each complete candidate. Select checks from the union of the batch's effects, the relevant predecessor changes, and their interactions. Per-change review and completion requirements still apply to every member. A batch is an integration and execution unit, not permission to hide an incomplete member.

For an admitted batch, advance trunk atomically to the validated final composition. Preserve each change's history and link each feature to that one admission record. This avoids publishing unvalidated intermediate trunk heads between the members. If individual prefixes are exposed as trunk heads instead, each prefix needs its own admissible evidence. A green final batch alone cannot establish that its prefixes worked.

When traffic is light, a batch of one keeps latency low. When compatible work is waiting, a small bounded batch amortizes CI setup and shared checks. Bound how long a ready change waits for peers. Tune size using measured batch failure rate, split cost, check overlap, and pending age. Keep batching in the core design; a singleton is simply its smallest case.

## Split failed pending batches

Suppose `T+A+B+C` fails a required behavioral check. Record the failure, keep trunk at `T`, and form dependency-valid diagnostic candidates. For example:

```text
pending candidate T+A+B+C   -> FAIL      trunk remains T
pending candidate T+A+B     -> PASS
comparison                  -> failure appears when C joins A+B

admit validated A+B         -> trunk becomes T+A+B
repair or park C; rebuild its affected speculative successors
```

This identifies an incompatible contribution in that context; it does not prove that C is defective in isolation. A and B can pass separately but fail together. Record such an interaction as a constraint or repair task instead of insisting on one guilty change. A dependency that cannot safely be separated stays with its dependent work, or both park.

Split recursively within a bounded diagnosis budget. Cancel or invalidate pending successor checks that included the failed composition; rebuild them against the actual admitted predecessors. Keep graph-independent work running. If the budget expires, park the unresolved subset with its evidence instead of merging it, retrying indefinitely, or marking all its members individually defective.

Running just the failed tests can accelerate diagnosis. Before promoting a newly formed subset, every required check still needs a fresh pass or a valid input-equivalence reuse record. Removing changes can alter behavior, so a pass from the larger batch does not automatically cover a smaller one. Mixed pass/fail results remain unresolved under [the failure policy](08-failures-and-recovery.md); splitting cannot turn nondeterminism into automatic clearance.

Normal batch splitting happens before promotion. Investigation of an escaped regression on already admitted trunk is a separate recovery path, with its own holds and recovery candidates.

## Global barriers and capacity

A change to the workspace manifest, lockfile, CI policy, selector, collector, or shared toolchain currently requires broad validation. Treat it as a barrier across the affected lanes: drain or include its predecessors, validate the barrier, then rebuild or revalidate descendants under the new inputs. Use the canonical full-selection rules until a narrower dependency model is demonstrated.

[Mergify's scopes model](https://docs.mergify.com/merge-queue/scopes/) provides useful precedents for explicit global barriers, build-system-derived scopes, and per-scope capacity limits. Our mapping uses the repository's own dependency and authority rules.

Every run consumes one global slot and whatever limits apply to its actual check and resource requirements. Apply lower concurrency caps to expensive browser checks or shared database resources by stable resource identity; temporary lanes can use the remaining capacity. Resource contention can constrain execution without falsely declaring the changes semantically dependent. Prioritize recovery, respect plan dependencies and rank, and age waiting work to avoid starvation.

## Compose independent lane results onto current trunk

Parallel lanes still converge on one trunk ref. Serializing its brief atomic update does not require serializing every lane's CI. If lane P promotes while unrelated lane W is validating, W's earlier full tree is no longer the final composition.

Recompose W onto the new trunk and create a new admission record for that exact candidate. Retain prior check results only when the intervening changes leave all their relevant inputs, contracts, policy, environment, and review scope unchanged. Re-run affected and global composition checks. If that argument is unknown, widen validation or establish ordering between the lanes. Never relabel the old run with a new commit ID.

This conditional reuse is what lets independent lanes progress without weakening candidate identity. A path-only label or an empty AST query is insufficient. If the current implementation cannot yet establish the reuse argument, it must revalidate the composed candidate; the missing capability stays explicit rather than silently treating lanes as independent. [Chapter 7](07-ast-and-ci-selection.md#carry-evidence-forward-when-trunk-advances) defines the per-check reuse rule, its fingerprints, and its fail-closed preconditions.

## Durable candidate evidence

Build the final commit object before validation where tooling observes commit metadata. Bind the admission record to:

| Identity                                                                          | Why it matters                                                                 |
| --------------------------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| Expected trunk parent and final candidate commit/tree                             | Establish the composition that is being promoted.                              |
| Batch members, graph version, dependency edges, effect sets, and resolution edits | Reproduce the integration and know what to invalidate.                         |
| Plan/contract revision and retained obligation set                                | Prevent approval of obsolete or reduced work.                                  |
| Policy, selector, graph, toolchain, image, environment, and fixture identities    | Explain selection and execution conditions.                                    |
| Required test IDs, observed outcomes, and explicit reuse links                    | Account for checks executed on this candidate or validly carried from another. |
| Per-member review verdicts, review scope, and completion                          | Prevent batching from concealing missing work or invalid approval.             |
| Authority classification                                                          | Distinguish advisory execution from protected admission.                       |

Ref promotion is a compare-and-swap against the expected trunk parent. A race causes recomposition and appropriate revalidation. Persist enough state to reconcile a crash after the ref moves: replay must neither land twice nor mark an unlanded member complete. Preserve current backup behavior: a pending GitHub push is recorded separately from a successful local admission.

## The admission decision

Promotion requires all of the following at the same time: the expected parent is still trunk; final candidate identity matches the admission record; required graph predecessors have landed; applicable policy and contracts match; every required check has admissible passing evidence; each member has valid review and is complete; and no applicable recovery hold forbids promotion. A missing or unknown condition refuses admission with a named reason.

A failed pending batch holds its affected descendants. A failure with unknown or global scope may require a wider hold. [Chapter 8](08-failures-and-recovery.md) governs the exceptional case of a regression discovered on trunk after admission.

The deterministic queue owns scope dependencies, batching, invalidation, diagnosis budgets, scheduling, and promotion. Agents repair implementation and resolve genuine disagreement. Keep these mechanics out of an agent's ad hoc merge loop.

---

[Contents](README.md) · [Previous](05-assurance-and-retention.md) · [Next](07-ast-and-ci-selection.md)
