# Agentic development with a trustworthy trunk

Draft proposal · 24 October 2026 · Feature `superfield-agentic-development-paradigm-report`

Agents continuously scout, plan, develop, and review small changes. A deterministic admission process validates their combined behavior and retained capabilities before advancing trunk. Dynamic integration lanes emerge from the live dependency graph and form pending batches outside trunk. Failed batches are split before admission; unrelated lanes continue. Speed comes from shared validation, less integration rework, better chunking, conservative CI selection, and justified reuse of evidence.

This is one proposal organized into chapters. The [engineering strategy](../../engineering-strategy.md) remains the adopted policy. The draft includes historical measurements, current-plan findings, proposed enforcement mechanisms, and the evidence required to adopt them.

## Reading order

| Chapter                                                         | Covers                                                                                   |
| --------------------------------------------------------------- | ---------------------------------------------------------------------------------------- |
| [1. Proposal and guarantees](01-proposal.md)                    | The recommendation, admission guarantees, and design choices.                            |
| [2. Evidence](02-evidence.md)                                   | Measured CI cost, stale runs, failures, and limitations.                                 |
| [3. Planning and chunks](03-planning-and-chunks.md)             | Continuous planning, bounded scouting, safe stubs, and work in progress.                 |
| [4. Development workflow](04-development-workflow.md)           | Worker attempts, independent review, feedback, and resumable execution.                  |
| [5. Assurance and retention](05-assurance-and-retention.md)     | Preserving delivered features and detecting weakened or missing tests.                   |
| [6. Integration and admission](06-integration-and-admission.md) | Dynamic lanes, pending batches, pre-admission splitting, barriers, and atomic promotion. |
| [7. AST and CI selection](07-ast-and-ci-selection.md)           | Sharp's actual capabilities, dependency analysis, shadow evaluation, and fallbacks.      |
| [8. Failures and recovery](08-failures-and-recovery.md)         | Retries, nondeterminism, suspect trunk, recovery, and harness release canaries.          |
| [9. Tooling and existing plan](09-tooling-and-plan.md)          | Responsibility boundaries, current forgectl work, and proposed capabilities.             |
| [10. Adoption and validation](10-adoption-and-validation.md)    | Rollout order, metrics, defeat cases, and adoption decisions.                            |
| [11. Prior art](11-prior-art.md)                                | Mergify, Scion, Zuul, SubmitQueue, incremental delivery, and test/merge research.        |
| [Measurement appendix](appendix-measurement-method.md)          | Source listings and reproduction conditions for the historical study.                    |
| [ctl task verdicts](appendix-ctl-task-verdicts.md)              | Fit, improve, distract, or misguided, with a reason, for each existing ctl plan task.    |

For the workflow first, read chapters 1, 3–8, then 10. Chapters 2, 9, and 11 supply the supporting evidence and implementation context.

## Evidence status

Historical CI measurements come from the study preserved at branch revision `e94c3061`. The subsequent source and live-plan review used that checkout and inspected trunk `2f18289f` where noted. The document synthesis adds no new performance measurements. Live feature status, tool versions, and scheduled-run health must be checked again when implementation begins.

The current same-user flowd deployment produces advisory evidence. Protected evidence requires actual separation of authority and writable state. Full configured CI also differs from every test in the repository; coverage exclusions remain explicit.
