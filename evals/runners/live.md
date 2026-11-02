# Runner: live (Tier 2)

> **Removed, 2 November 2026.** The `sf-eval` runner crate that this page describes is deleted (`sf-remove-unused-crates`). Read what follows as the design record. The scenario data and the Tier-2 gate scripts stay.

> The engine that drives any scenario through the **real** appliance and a real
> model, counting turns. This is the e2e-equivalent runner, implemented in
> the removed `sf-eval` crate (binary + grader library). The GitHub Actions workflow that
> ran it is retired, and no forgectl job runs it (`evals/README.md`).

## What it does

Scenario-agnostic. Given a scenario dir, it:

1. **Reset** — clear the workspace (`gardening_cursor`, `page_revisions`,
   `project_nodes` for the workspace id).
2. **Seed** — `superfield garden <scenario>/seed/*.md --workspace-id <id>`.
3. **Boot** — `superfield serve` (auto-starts the gardening loop).
4. **Deterministic floor** — before observing any live turn, compute the rungs
   that do not depend on the live-LLM loop converging — `seed` (the seed corpus
   exists), `ingest` (embedded blocks were ingested), and `semantic_search` (the
   governed embedder retrieves a seeded block) — and flush `result.json`. A
   failed floor is a real broken resource: the runner records it and exits
   non-zero (loud), never a fake green.
5. **Poll & count turns** — poll `orchestrator.gardening_cursor`; increment the
   turn count each time the step advances; run the scenario's graders each poll;
   re-flush `result.json` each poll so the latest state is always durable.
6. **Stop** — on acceptance (all gating rungs pass), when `TURN_BUDGET` is
   exhausted, or when the wall-clock deadline (`SF_EVAL_DEADLINE_SECS`) is hit.
7. **Emit** — `result.json` under `results/<scenario>/<workspace-id>/` is written
   incrementally from step 4 on, so the artifact exists (with real, executed rung
   verdicts) even if the live loop never converges within the CI job wall.
   Alongside it the runner persists the agent's **work products** next to
   `result.json`, also incrementally: `project-graph.md` (the exact markdown the
   rung-1 grader reads, refreshed each poll; an explicit marker when no graph is
   derived yet), `candidate-<seq>.json` (the rung-2 `merge_result` evidence — the
   merge summary; legitimately absent when no compiling candidate exists), and
   `turns.json` (the per-turn `page_revisions` content + provenance). The retired CI
   workflow captured the process logs under `_logs/` (appliance, opencode server,
   scenario observer) and uploaded the whole `results/todo-app/**` tree.

## Turn = one completed gardening step

The loop has 9 steps per pass (`StrategyResearch → … → CodeChangeProposal`),
then a 60s sleep. Turns are counted by observing the cursor advance, corroborated
by the `nexum.page_revisions` row count.

## Result shape

```json
{
  "scenario": "todo-app",
  "workspace_id": "…",
  "accepted": true,
  "turns_to_acceptable": 14,
  "turns_used": 14,
  "turn_budget": 60,
  "elapsed_seconds": 920,
  "page_revisions": 6,
  "rungs": { "project_graph": true, "compiling_candidate": true },
  "deterministic": { "seed": true, "ingest": true, "semantic_search": true },
  "browser_smoke": "pass"
}
```

`rungs` are the live (gating) acceptance bar; `deterministic` is the offline
floor (seed/ingest/semantic-search) emitted up front. `accepted` depends only on
`rungs`; a budget- or deadline-stopped run still carries a passing `deterministic`
floor so the artifact stays meaningful (issue #780).

## Knobs

`WORKSPACE_ID`, `TURN_BUDGET`, `POLL_INTERVAL`, `STUDIO_URL`, `BIND`,
`SF_OPENCODE_SERVER`, and any grader-specific env (e.g. `SF_EVAL_JUDGE_CMD`).
Requires a **live** model, not the fixture executor. CI gets one keylessly:
`SF_LLM_PROVIDER=opencode-server` points the loop at a local `opencode serve`
that drives OpenCode's free Big Pickle (GLM-4.6) — a fresh install needs no API
key and no login.

## Rough edges to design around

- **Poll-based turn counting** — a step finishing faster than `POLL_INTERVAL`
  can be missed between polls; treat the count as a near-lower-bound and lean on
  `page_revisions` to corroborate.
- **Non-determinism** — for a real metric, run the scenario _k_ times and report
  the distribution of `turns_to_acceptable`, not a single number (see
  [`docs/eval-design.md`](../../docs/eval-design.md) §Handling non-determinism).

## Corpus mode (`sf-eval corpus`, Tier-2 whole-loop harness, issue #863)

`sf-eval run` above drives **one** scenario. `sf-eval corpus` drives **every**
scenario under `evals/scenarios/` (the discovery contract in
[`evals/README.md`](../README.md#scenario-directory-discovery-contract-tier-2-corpus))
through this same live-runner pipeline, sequentially, against the one
already-booted appliance and live model endpoint:

```
sf-eval corpus --scenarios-root <dir> [--results-root <dir>] \
               [--turn-budget N] [--poll-interval-secs S] \
               [--endpoint-health-addr <host:port>] [--scenario-cmd <path>]
```

For each discovered scenario it seeds the intent (`superfield garden
<scenario>/seed/*.md --workspace-id <fresh-uuid>`) then re-invokes `sf-eval
run` to observe it — "reset" is implicit in the fresh workspace id, so there is
no shared state to clear between scenarios. One green/red
`ScenarioVerdict` is recorded per
scenario (red names the failing stage: `deterministic_floor`, `rungs`, `seed`,
or `process_error`), aggregated into `<results-root>/corpus-result.json`
(layered on top of, not replacing, each scenario's own per-scenario
`result.json` above). The process exits `0` iff every scenario is green.

`--endpoint-health-addr` runs a reachability precheck against the live model
endpoint before any scenario executes; unreachable fails the whole corpus
loud — every scenario recorded red (`endpoint_unreachable`), never a skip.
An empty or unreadable `--scenarios-root` likewise exits non-zero rather than
vacuously passing. `--scenario-cmd` overrides the per-scenario execution
command; production runs never set it, but it is how
the removed `sf-eval` crate
exercises the driver hermetically (no live model or database) via the
`green-scenario` / `red-scenario` fixtures at
the removed `sf-eval` crate.

Nothing schedules this invocation. The nightly GitHub Actions workflow that
booted the appliance and ran it is retired (docs/eval-design.md, "Tier 2").
