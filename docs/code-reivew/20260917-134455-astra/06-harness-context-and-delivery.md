# Harness, context and delivery

## Vendor failover

workctl owns an ordered vendor/model policy per flow, with explicit capability requirements, cost ceilings and retry budget. Separate transport/rate-limit failures from invalid responses and engineering failure. Back off transient provider failures; move to the next eligible vendor after the configured threshold. A completed tool action is never replayed merely because a model call timed out. Persist invocation ID, vendor/model, attempt, input digest, known output and side-effect/recovery references before advancing the flow.

Failover can continue from a summarized durable task state, but must not assume vendor sessions or hidden reasoning are portable. Reconstruct context from visible transcript, files and operation IDs. Unknown external effects require reconciliation. Exhausted vendors park with a typed reason and next eligible retry time. The circuit breaker is provider-scoped so one unavailable vendor does not repeatedly stall every feature. Scope these choices to workctl; forgectl remains unaware of models.

Test rate limiting, outages, malformed responses, model incompatibility, exhausted cost budget and controller restart during invocation. Test a timeout after an admitted CI/push action: fallback must recover its operation instead of duplicating it.

## Restart and claim ownership

Persist the mapping from feature claim to worker execution and runtime identity before spawning. On restart, reconcile existing workers before selecting new work. A PID alone is not a durable identity; use execution IDs plus a runtime identity/start marker. Renew a claim explicitly within its lease and stop new mutation work if ownership is lost. A worker's claim is neither an execution credential nor proof that a gate passed. Durable parking from artifact 02 is part of this same controller state.

## contextctl

Keep contextctl outside the first MVP. Give it a concrete future contract now: a deterministic assembler taking an explicit repo revision/workspace snapshot, task ID, instruction roots, allowed sources and token budget, returning a context manifest and ordered content bundle. Each item records source/path, revision or digest, selection reason, trust classification, size and truncation. Record omitted items and why. The caller chooses the model/tokenizer profile; estimates are labeled when exact tokenization is unavailable.

Preserve instruction precedence and distinguish instructions from retrieved data. Repository text, logs and external documents cannot elevate their own authority. Secrets and controller credentials are excluded at source; pattern redaction is defense in depth. Deny traversal/symlink escapes from declared source roots. Working-tree context is explicitly labeled as mutable and hashed into a snapshot rather than misrepresented as the committed revision.

Start with deterministic selection: task spec, applicable instructions, declared touchpoints, relevant interfaces/tests and bounded recent outcomes. Retrieval/ranking may later add candidates, but selection remains explainable and cannot override required instructions or permissions. Overflow must report missing required context rather than silently truncating an instruction hierarchy. Cache on source digest, task/spec revision, selection-policy version and budget; invalidate on any change.

Expose a library and CLI consuming versioned data; workctl calls it for context preparation. contextctl owns no feature scheduling, authority grants, model invocation or secret retrieval. Acceptance tests cover repeatability, invalidation, budget overflow, malicious retrieved instructions, source escapes and secret exclusion.

## Installation and adoption

Provide separately named developer and protected profiles. A protected installer creates the service account, directories, key custody, runtime permissions, policy and service/watchdog units; it verifies the worker has no alternate path to the runtime socket or protected push. Test installation from a clean VM, not only a same-user fixture. Startup diagnostics name which profile is actually active and why qualification failed. Do not infer isolation from config labels alone.

Qualify real v2 service wiring before treating archived library features as delivered behavior. Keep v1 only for an explicit migration period and prohibit implicit downgrade after TLS/authentication failure. Retire UID-derived authority after client qualification; a Unix transport, if retained, must use the same session rules. Promote the release tool only after the repository's required gates and clean merged tree, per AGENTS.md.

## Proposed delivery slices and proof

1. Authority request validation, protected installation, real service handlers and durable admission recovery. Demonstrate a malicious client cannot choose privileged mounts/env or fabricate a passing gate.
2. Sequential attempt provenance, watchdog, signed receipts and exact candidate push. Demonstrate crash/retry recovery and a trunk move forcing retest.
3. workctl restart/parking/failover/status and unattended dogfood. Demonstrate claim recovery, bounded retries and cause-based resumption.
4. Workflow schema migration and job DAGs with the explicitly versioned aggregate evidence policy. Demonstrate build/test workspace preservation and parallel artifact provenance.
5. Multi-node claim transport, trust enrollment and administrative grant inventory/revocation. Demonstrate partition semantics and stale-authority bounds.
6. Semantic groups migration and contextctl as independent later work.

These are engineering dependency recommendations, not changes to the current `forgectl` plan. The live ledger still selects the v2 provenance feature. Any adopted reorder or new feature specification must go through the ledger's authorized planning workflow.

For the product thesis, use the phase-2 proposal's matched corpus and at least five runs per arm: identical models, budgets, task snapshots and hardware; compare coordination calls/tokens, duplicate work, spin, time to merge, parked causes and correctness. Publish distributions, failures and cost, not only a success example. This repository's no-PR workflow remains unchanged; a GitHub-based evaluation arm would run only in an explicitly scoped external fixture.

Sources: [phase-2 MVP and evaluation](../../plan/phase2-ctl-plan.md), [README component scope](../../../README.md), [current ownership](../../flowd-transports.md#5-proposed-ownership-and-interfaces).
