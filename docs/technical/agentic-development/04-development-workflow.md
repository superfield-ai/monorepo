# 4. Development, review, and feedback

[Contents](README.md) · [Previous](03-planning-and-chunks.md) · [Next](05-assurance-and-retention.md)

There are no fleet-wide planning, coding, and integration phases. Each work item moves through its own states. A merge, a failed experiment, a scope expansion, or a changed contract wakes the relevant planner. Other independent work continues.

```mermaid
flowchart LR
    N[Need and existing behavior] --> S[Bounded scout]
    S --> P[Small change with contracts]
    P --> D[Develop in isolated workspace]
    D --> C[Immutable candidate]
    C --> Q[Pending batches in dynamic lanes]
    Q --> V[Required checks and retention tests]
    Q --> R[Independent review]
    V --> G{Admission satisfied?}
    R --> G
    G -->|yes| T[Atomic advance of trunk]
    G -->|failed batch| B[Split pending batch]
    B --> Q
    G -->|repair or unknown| D
    T --> P
    T --> A[Full audits and runtime observation]
    A -->|regression| H[Hold promotion and prepare recovery]
    H --> Q
```

| Step    | Concrete output                                                                                                       | Exit rule                                                                                   |
| ------- | --------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| Scout   | Evidence about current code, uncertainty, dependencies, existing tests, and a candidate decomposition                 | Enough evidence to implement the next small change; unresolved product decisions are named. |
| Plan    | Versioned intent, acceptance cases, retained obligations, expected touchpoints, dependencies, and completion boundary | A reviewer can tell what success and accidental loss would look like.                       |
| Develop | Immutable changeset, relevant tests, changed assumptions, and execution record                                        | Real implementation for the chunk, or an explicit blocked result.                           |
| Compose | Pending batch over trunk and required graph predecessors, with all resolution edits recorded                          | No unresolved conflict; all changes belong to the candidate being checked.                  |
| Verify  | Required test identities, selection reasons, observed outcomes, retention evidence, and independent review            | No missing result, unexplained failure, unauthorized obligation removal, or stale approval. |
| Admit   | Compare-and-swap from the expected trunk parent to the checked candidate                                              | Parent, candidate, plan revision, policy, and evidence still match.                         |
| Observe | Escaped regressions, selection misses, performance changes, and new work                                              | Findings update the plan and admission policy without silently rewriting earlier results.   |

The planner owns completeness across chunks. A worker owns implementation and conflict repair for its chunk. An independent verifier challenges behavior and test changes. Deterministic harness code owns evidence validation and ref movement. One agent should not have to plan the whole product, repair every worker's conflict, review everything, and operate the queue.

Scouting, test authoring, implementation, and review are roles, not a requirement to spawn four agents for every trivial change. Use separate sessions where independent judgment matters; use ordinary deterministic checks for mechanical facts.

## Fit the existing development flow

At the reviewed branch revision, `ci/workctl-flows/develop-feature.yaml` contains a single `build` prompt with a text response. It passes the criteria, test plan, handoff, and touchpoints to the worker, asks for `fast`, and requests a commit and `DONE` or `BLOCKED`. Selection, claims, sync, and admission belong to the harness.

The live plan records completion holds and improved round outcomes. Keep those protections and bind the available CI digest, blocker, and status fields into retry prompts. A prompt that asks an agent to run a check is advisory evidence; a harness-owned check produces a recorded result for a named candidate.

Use the flow engine's existing deterministic steps, conditions, and structured outputs where they fit. Add resumable event waits, bounded visits, cross-step output binding, and reviewer permissions only where the current schema cannot express the workflow. Keep executable examples aligned with the implemented schema rather than publishing invented YAML as a runnable flow.

## A bounded attempt

| Outcome                                 | Harness action                                                                                  |
| --------------------------------------- | ----------------------------------------------------------------------------------------------- |
| A new implementation commit             | Freeze the candidate identity, precheck, and prepare validation.                                |
| `BLOCKED` with an actual owner decision | Record the reason in the plan and park dependent work.                                          |
| A harness capability is missing         | File or reuse the owning ctl feature with evidence, then park the dependent work.               |
| No new commit and no changed evidence   | Count no progress; do not start another identical CI cycle.                                     |
| CI failure or review finding            | Return test identities, assertion context, candidate revision, and relevant logs to the worker. |
| Conflict during composition             | Return named paths and both intended contributions; resolution produces a new candidate.        |
| Repeated unresolved attempts            | Preserve the work and execution record, then park it with a bounded, actionable handoff.        |

A failed pending batch triggers bounded splitting and diagnosis in the queue. Return an attributed defect or interaction to its worker; do not start by asking every worker in the batch to repair unrelated code. A validated subset may proceed while unresolved work remains queued.

A worker may repair implementation and its tests in the same attempt. Changes to expected behavior, accepted contracts, or admission requirements require the authority already defined for those changes. Previously authorized decisions remain valid and do not need repeated confirmation.

Independent review starts from the criteria, retained contracts, actual diff, changed tests, and recorded evidence. It does not depend on the developer's explanation being correct. Parallel review is useful when it can examine a stable candidate; any later repair invalidates affected approval and evidence.

---

[Contents](README.md) · [Previous](03-planning-and-chunks.md) · [Next](05-assurance-and-retention.md)
