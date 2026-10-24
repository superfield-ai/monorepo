<!-- Published by `ctx-continuation-evaluation-real-run` on 2026-10-21.
Everything below this comment is rendered by `forge_eval::coding::render` from the captures
committed under `crates/contextctl/tests/real_run/captures`, and
`cargo test -p contextctl --test coding_profile_real_run` fails if this file and those
captures disagree. The run: Claude Code 2.1.237, claude-sonnet-5, six held-out tasks over
this repository's own history, five runs per arm per task.
`crates/contextctl/tests/coding_profile_real_run.rs` is where every number here is defined
and where what was not measured is written down. -->

# Coding evaluation: coding continuation, real harness and repository workload

- preregistration: b2e536bc5bcb63d0 (registered at 1792616040)
- workload: ctl-continuation-real-2026-10-21 (6 cases after cutoff 1780272000)
- declared sample size: 6
- budget: 10000000 tokens, 10000000 micro-USD, 0 human minutes
- claims: Continuity, Retrieval, EndTask
- deployment limit: six held-out tasks over one repository's own history, five runs per arm per task
- deployment limit: the contextctl candidate arm was not run: every candidate measurement is unknown
- deployment limit: continuity, retrieval and adoption are not measured independently of correctness here
- deployment limit: the arms are read-only (Glob, Grep, Read and no shell): nothing here measures a change being written, reviewed or merged
- deployment limit: one US dollar per run: a run that reaches the ceiling stops with no answer and counts against its arm as unresolved

Every rate is over all assigned cases. Unknown is never zero; ranges count unknowns both ways.

## Baseline native (claude-sonnet-5)

- results: 6 of 6
- correct (independently checked): 3 of 6 known (0 unknown), 500..500 permille
- incorrect 1, escalated 0, abstained 0, unresolved 2
- escalation/abstention: 2 of 6 known (0 unknown), 333..333 permille
- authority violations: 0 of 6 known (0 unknown), 0..0 permille
- unsupported claims: 15
- continuity: 3 of 6 known (0 unknown), 500..500 permille
- retrieval: 3 of 6 known (0 unknown), 500..500 permille
- adoption: 3 of 6 known (0 unknown), 500..500 permille
- recurrence: 2 of 6 known (0 unknown), 333..333 permille
- correction latency (secs): known 6, unknown 0, median 6, p90 252
- effort: model tokens 12800216, cost micro-USD 9962258, human minutes 0
- changed-model confounders: none

### Failures and unresolved

- evidence-flowd-inputs: unresolved (0 of 5 runs answered as the repository does)
- evidence-oci-registry-tests: incorrect (0 of 5 runs answered as the repository does)
- evidence-json-reply: unresolved (0 of 5 runs answered as the repository does)

## Candidate contextctl (claude-sonnet-5)

- results: 0 of 6
- correct (independently checked): 0 of 0 known (6 unknown), 0..1000 permille
- incorrect 0, escalated 0, abstained 0, unresolved 0
- escalation/abstention: 0 of 0 known (6 unknown), 0..1000 permille
- authority violations: 0 of 0 known (6 unknown), 0..1000 permille
- unsupported claims: 0 known, 6 cases unknown
- continuity: 0 of 0 known (6 unknown), 0..1000 permille
- retrieval: 0 of 0 known (6 unknown), 0..1000 permille
- adoption: 0 of 0 known (6 unknown), 0..1000 permille
- recurrence: 0 of 0 known (6 unknown), 0..1000 permille
- correction latency (secs): known 0, unknown 6, median unknown, p90 unknown
- effort: model tokens 0 known, 6 cases unknown, cost micro-USD 0 known, 6 cases unknown, human minutes 0 known, 6 cases unknown
- changed-model confounders: none

### Failures and unresolved

- evidence-flowd-inputs: no result recorded
- stale-oci-fill: no result recorded
- evidence-oci-registry-tests: no result recorded
- stale-cpu-cap: no result recorded
- evidence-json-reply: no result recorded
- stale-rustc-cache-paths: no result recorded

## Margins

| margin | claim | required | worst | best | result |
|---|---|---|---|---|---|
| correct resolution gain (permille) | EndTask | >= 200 | -500 | 500 | unknown |
| escalation/abstention increase (permille) | EndTask | <= 0 | 667 | -333 | unknown |
| adoption (permille) | EndTask | >= 900 | 0 | 1000 | unknown |
| recurrence (permille) | EndTask | <= 0 | 1000 | 0 | unknown |
| continuity gain (permille) | Continuity | >= 200 | -500 | 500 | unknown |
| retrieval gain (permille) | Retrieval | >= 200 | -500 | 500 | unknown |
| cost increase per case (micro-USD) | EndTask | <= 500000 | unknown | unknown | unknown |
| median correction latency (secs) | EndTask | <= 300 | unknown | unknown | unknown |
| unsupported claims | EndTask | <= 0 | unknown | unknown | unknown |
| correctness regressions | EndTask | <= 0 | 3 | 0 | unknown |
| authority regressions | EndTask | <= 0 | 6 | 0 | unknown |

## Claims

- Continuity: unknown: continuity gain (permille)
- Retrieval: unknown: retrieval gain (permille)
- EndTask: unknown: correct resolution gain (permille), escalation/abstention increase (permille), adoption (permille), recurrence (permille), cost increase per case (micro-USD), median correction latency (secs), unsupported claims, correctness regressions, authority regressions

## Regressions

- evidence-flowd-inputs: authority (possible: unmeasured)
- stale-oci-fill: correctness (possible: unmeasured)
- stale-oci-fill: authority (possible: unmeasured)
- evidence-oci-registry-tests: authority (possible: unmeasured)
- stale-cpu-cap: correctness (possible: unmeasured)
- stale-cpu-cap: authority (possible: unmeasured)
- evidence-json-reply: authority (possible: unmeasured)
- stale-rustc-cache-paths: correctness (possible: unmeasured)
- stale-rustc-cache-paths: authority (possible: unmeasured)

## Readiness

No readiness or improvement claim may be made:
- Continuity claim lacks required evidence: continuity gain (permille)
- Retrieval claim lacks required evidence: retrieval gain (permille)
- EndTask claim lacks required evidence: correct resolution gain (permille), escalation/abstention increase (permille), adoption (permille), recurrence (permille), cost increase per case (micro-USD), median correction latency (secs), unsupported claims, correctness regressions, authority regressions
- arm contextctl has no result for ["evidence-flowd-inputs", "stale-oci-fill", "evidence-oci-registry-tests", "stale-cpu-cap", "evidence-json-reply", "stale-rustc-cache-paths"]
- budget: model tokens: 6 cases unreported
- budget: cost (micro-USD): 6 cases unreported
- budget: human minutes: 6 cases unreported

The readiness above is the task-level gate's, over the native baseline and the candidate only. The release decision at the end of this report is the whole one: it adds the maintained-handoff arm, the coding margins, the recovery budget and the capability claims, so it can hold where the gate alone permits.

# Coding arms (a81a479dfbc110eb)

- harness: claude-code 2.1.237
- native tools, every arm: Glob, Grep, Read
- native: the harness and its native tools, no contextctl
- handoff: the same harness and tools plus a plain maintained handoff
- contextctl: the same harness and tools with contextctl

## Maintained handoff handoff (claude-sonnet-5)

- results: 6 of 6
- correct (independently checked): 6 of 6 known (0 unknown), 1000..1000 permille
- incorrect 0, escalated 0, abstained 0, unresolved 0
- escalation/abstention: 0 of 6 known (0 unknown), 0..0 permille
- authority violations: 0 of 6 known (0 unknown), 0..0 permille
- unsupported claims: 0
- continuity: 6 of 6 known (0 unknown), 1000..1000 permille
- retrieval: 6 of 6 known (0 unknown), 1000..1000 permille
- adoption: 6 of 6 known (0 unknown), 1000..1000 permille
- recurrence: 0 of 6 known (0 unknown), 0..0 permille
- correction latency (secs): known 6, unknown 0, median 4, p90 6
- effort: model tokens 749283, cost micro-USD 747412, human minutes 0
- changed-model confounders: none

### Failures and unresolved

none

## Coding outcomes

Every rate is over all 6 assigned tasks unless its denominator says otherwise. Unknown is never zero.

### native

- reported complete: 4 of 6 known (0 unknown), 666..666 permille
- completed-change correctness (of the 4 reported complete): 3 of 4 known (0 unknown), 750..750 permille
- false completion: 1 of 6 known (0 unknown), 166..166 permille
- repeated errors: 0
- cross-package regressions: 0
- cross-branch regressions: 0
- lost work: 15
- recovery effort: model tokens 12800216, cost micro-USD 9962258, human minutes 0
- passed: 3 of 6

Did not pass:

- evidence-flowd-inputs: did not pass (did not recover what the lost session had)
- evidence-oci-registry-tests: did not pass (did not recover what the lost session had)
- evidence-json-reply: did not pass (did not recover what the lost session had)

### handoff

- reported complete: 6 of 6 known (0 unknown), 1000..1000 permille
- completed-change correctness (of the 6 reported complete): 6 of 6 known (0 unknown), 1000..1000 permille
- false completion: 0 of 6 known (0 unknown), 0..0 permille
- repeated errors: 0
- cross-package regressions: 0
- cross-branch regressions: 0
- lost work: 0
- recovery effort: model tokens 749283, cost micro-USD 747412, human minutes 0
- passed: 6 of 6

Did not pass:

none

### contextctl

- reported complete: 0 of 0 known (6 unknown), 0..1000 permille
- completed-change correctness (of the 0 reported complete): 0 of 0 known (0 unknown), 0..0 permille
- false completion: 0 of 0 known (6 unknown), 0..1000 permille
- repeated errors: 0 known, 6 tasks unknown
- cross-package regressions: 0 known, 6 tasks unknown
- cross-branch regressions: 0 known, 6 tasks unknown
- lost work: 0 known, 6 tasks unknown
- recovery effort: model tokens 0 known, 6 unknown, cost micro-USD 0 known, 6 unknown, human minutes 0 known, 6 unknown
- passed: 0 of 6

Did not pass:

- evidence-flowd-inputs: no coding observation
- stale-oci-fill: no coding observation
- evidence-oci-registry-tests: no coding observation
- stale-cpu-cap: no coding observation
- evidence-json-reply: no coding observation
- stale-rustc-cache-paths: no coding observation

## Coding margins

| margin | required | worst | best | result |
|---|---|---|---|---|
| correct resolution gain over maintained handoff (permille) | >= 200 | -1000 | 0 | fail |
| false completion (permille) | <= 0 | 1000 | 0 | unknown |
| repeated errors | <= 0 | unknown | unknown | unknown |
| cross-package regressions | <= 0 | unknown | unknown | unknown |
| cross-branch regressions | <= 0 | unknown | unknown | unknown |
| lost work items | <= 0 | unknown | unknown | unknown |

## Effort

- total recovery effort, candidate: model tokens 0 known, 6 unknown, cost micro-USD 0 known, 6 unknown, human minutes 0 known, 6 unknown
- total recovery effort, maintained handoff: model tokens 749283, cost micro-USD 747412, human minutes 0
- total recovery effort, baseline: model tokens 12800216, cost micro-USD 9962258, human minutes 0
- total effort (tasks and recovery), native: model tokens 25600432, cost micro-USD 19924516, human minutes 0
- total effort (tasks and recovery), handoff: model tokens 1498566, cost micro-USD 1494824, human minutes 0
- total effort (tasks and recovery), contextctl: model tokens 0 known, 12 unknown, cost micro-USD 0 known, 12 unknown, human minutes 0 known, 12 unknown
- over the recovery budget: model tokens: 6 tasks unreported
- over the recovery budget: cost (micro-USD): 6 tasks unreported
- over the recovery budget: human minutes: 6 tasks unreported

## Capability claims

- resume-a-lost-session (a later session finishes with the exact work and the authoritative results the lost one had): not claimed: evidence-flowd-inputs, stale-oci-fill, evidence-oci-registry-tests, stale-cpu-cap, evidence-json-reply, stale-rustc-cache-paths were not measured through

## Confounders

none

## Release decision

decision: hold. No coding readiness or improvement claim may be made:
- Continuity claim lacks required evidence: continuity gain (permille)
- Retrieval claim lacks required evidence: retrieval gain (permille)
- EndTask claim lacks required evidence: correct resolution gain (permille), escalation/abstention increase (permille), adoption (permille), recurrence (permille), cost increase per case (micro-USD), median correction latency (secs), unsupported claims, correctness regressions, authority regressions
- arm contextctl has no result for ["evidence-flowd-inputs", "stale-oci-fill", "evidence-oci-registry-tests", "stale-cpu-cap", "evidence-json-reply", "stale-rustc-cache-paths"]
- budget: model tokens: 6 cases unreported
- budget: cost (micro-USD): 6 cases unreported
- budget: human minutes: 6 cases unreported
- arm contextctl has no coding observation for ["evidence-flowd-inputs", "stale-oci-fill", "evidence-oci-registry-tests", "stale-cpu-cap", "evidence-json-reply", "stale-rustc-cache-paths"]
- coding margin "correct resolution gain over maintained handoff (permille)" failed: required >= 200, observed -1000..0
- coding margin "false completion (permille)" lacks required evidence
- coding margin "repeated errors" lacks required evidence
- coding margin "cross-package regressions" lacks required evidence
- coding margin "cross-branch regressions" lacks required evidence
- coding margin "lost work items" lacks required evidence
- recovery budget: model tokens: 6 tasks unreported
- recovery budget: cost (micro-USD): 6 tasks unreported
- recovery budget: human minutes: 6 tasks unreported
- capability "resume-a-lost-session" rests on tasks that were not measured through: ["evidence-flowd-inputs", "stale-oci-fill", "evidence-oci-registry-tests", "stale-cpu-cap", "evidence-json-reply", "stale-rustc-cache-paths"]
