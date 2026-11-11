# evals/

<!-- SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: evals/ (503 lines of specs, runner crate deleted) has no consumer while scripts/ci-gates.sh still runs its Tier-2 gate self-test in the fast gate; the owner records keep (consumer and milestone) or delete in docs/engineering-strategy.md, and a delete removes that self-test from the fast gate. -->

> **Removed, 2 November 2026.** The `sf-eval` runner crate that this page describes is deleted (`sf-remove-unused-crates`). Read what follows as the design record. The scenario data and the Tier-2 gate scripts stay.

Evaluations of the Superfield **AI processes** — the autonomous gardening loop
that turns intent into software. This is the home of our equivalent of an
end-to-end test: the artifacts that confirm a user is getting what they expect
from running the appliance.

> **Specs here, code in the removed `sf-eval` crate.** This tree holds the scenario data
> and the markdown specs for each runner/grader; the Rust grader library + the
> `sf-eval` live-runner binary that execute them live in
> the removed `sf-eval` crate (issue #748). Run outputs land in
> `results/` (gitignored). See [`docs/eval-design.md`](../docs/eval-design.md)
> for the full design and the Tier 0–3 pyramid.

## Three concepts (keep them separate)

| Concept      | Answers                                         | Lives in     | Example                                            |
| ------------ | ----------------------------------------------- | ------------ | -------------------------------------------------- |
| **Scenario** | _What are we testing, and what counts as pass?_ | `scenarios/` | `todo-app` — build a To Do app                     |
| **Runner**   | _How do we execute and measure?_                | `runners/`   | `live` — seed → serve → poll turns → grade         |
| **Grader**   | _How do we check one thing?_                    | `graders/`   | `project-graph` — does the graph describe the app? |

A scenario is **data** (inputs + acceptance bar). A runner is the **engine**
that drives any scenario. A grader is a **reusable check** a scenario's
acceptance bar is composed from. Adding a second scenario is then cheap: a new
`scenarios/<name>/` dir reusing the existing runners and graders unchanged.

## Layout

```
evals/
  README.md                   ← you are here
  scenarios/                  ← the fixtures (data only, one dir per case)
    todo-app/
      README.md               ← the scenario spec
      seed/todo-seed.md       ← intent gardened in at kickstart
      acceptance.md           ← the acceptance bar (rungs) for THIS scenario
      snapshot/               ← (future) frozen brain state to start from
  graders/                    ← reusable checks, referenced by scenarios
    project-graph.md
    compiling-candidate.md
    browser-smoke.md
  runners/                    ← the engines (specs now, code later)
    live.md                   ← Tier 2: live run, counts turns
    replay.md                 ← Tier 1: replay an episode trace
  results/                    ← run outputs (gitignored)
```

## Running an eval by hand

GitHub Actions used to run this eval (`eval-todo-app.yml`, and the nightly
`eval-tier2-nightly.yml`). Both workflows are retired, because forgectl CI
through flowd is the only CI (`monorepo-remove-gh-actions`). The CI lane has no
egress and no model key, so no forgectl job runs a live eval. Run it by hand on
a host with Docker and network access. The retired workflows ran these steps:

1. Start a pgvector Postgres and export `DATABASE_URL` to it.
2. Install the governed weights: `bash scripts/fetch-embed-weights.sh <dir>`,
   then export `NEXUM_MODEL_DIR=<dir>`.
3. Build: `cargo build --bin superfield` and `cargo build -p sf-eval --bin sf-eval`.
4. Boot the appliance: `SF_START_DAEMON=1 cargo run --bin superfield -- serve`,
   with the model settings (`SF_LLM_PROVIDER`, `SF_LLM_MODEL`, and
   `SF_LLM_API_KEY` or a local `opencode serve`) in the environment.
5. Seed the intent: `cargo run --bin superfield -- garden
evals/scenarios/todo-app/seed/*.md --workspace-id <uuid>`.
6. Run the scenario: `cargo run -p sf-eval --bin sf-eval -- run --scenario
evals/scenarios/todo-app --turn-budget <n> --workspace-id <uuid>`.
7. For the Tier-2 verdict, wrap the result with
   `scripts/eval-tier2-nightly-aggregate.py` and gate it with
   `scripts/eval-tier2-nightly-gate.sh` (docs/eval-design.md, "Tier 2").

`result.json` lands at `evals/results/todo-app/<workspace-id>/result.json`
(gitignored).

## Why scenario-first (not `tier1/`, `tier2/`)

Tiers are a property of the _runner_, not the test material, and one scenario is
exercised by multiple tiers (the same scenario's live trace is later replayed by
Tier-1 graders). Keeping the test material in one place per scenario means you
describe the To Do app once, not once per tier.

## Scenario-directory discovery contract (Tier-2 corpus)

The Tier-2 corpus driver (docs/eval-design.md sequencing item 2, #863,
`sf-eval corpus` — see below) runs **every** scenario under
`evals/scenarios/`, not just `todo-app`. What counts as a discoverable
scenario is a pinned contract, implemented as
`sf_eval::discover_scenarios` — a
directory under `evals/scenarios/` qualifies iff it has:

- a `README.md` at the scenario root (the spec, as above),
- an `acceptance.md` at the scenario root containing a rung table (mirroring
  the `| Rung | ... |` table `todo-app/acceptance.md` uses), and
- a `seed/` subdirectory containing at least one `.md` seed-intent file.

A directory missing any of these fails discovery loudly (naming the scenario
and the missing piece) rather than being silently skipped, so a malformed
scenario directory cannot quietly drop out of the corpus run. This is the
layout the `icp-fidelity` scenario (#865) mirrors so it is enumerable by the
same driver without a special case. A fixture corpus proving both a
discoverable green and red scenario lives at
the removed `sf-eval` crate
for #864's nightly-workflow gate-script development.

## Corpus aggregate `result.json` envelope (Tier-2 corpus)

Layered on top of (never replacing) the per-scenario `result.json` convention
(issue #780), the corpus driver additionally emits one aggregate envelope with
exactly one `sf_eval::ScenarioVerdict` per
enumerated scenario — `green`/`red`, with a `failing_stage` named whenever a
scenario is red — and the harness process exits `0` iff every scenario is
green. See
the removed `sf-eval` crate
and
`result.mixed.json`
for example envelopes.

## Invoking the corpus driver (`sf-eval corpus`)

```
cargo run -p sf-eval --bin sf-eval -- corpus \
  --scenarios-root evals/scenarios \
  --results-root evals/results \
  --endpoint-health-addr 127.0.0.1:4096
```

Enumerates `--scenarios-root` (the discovery contract above), then — for each
discovered scenario, **sequentially**, against the one already-booted
appliance and live model endpoint — seeds the scenario's intent and observes
it through [`sf-eval run`](runners/live.md) (the existing Tier-2 live runner:
deterministic floor, poll-and-grade, emit). "Reset" between scenarios is
implicit: each scenario gets a fresh workspace id, so there is no shared state
to clear. One `ScenarioVerdict` is recorded
per scenario — green, or red naming the failing stage
(`deterministic_floor`, `rungs`, `seed`, `process_error`) — aggregated into
`<results-root>/corpus-result.json`. The process exits `0` iff every scenario
is green; a discovery failure or an empty corpus also fails non-zero (never a
vacuous green for zero scenarios executed).

`--endpoint-health-addr <host:port>` runs a reachability precheck against the
live model endpoint **before** any scenario executes — unreachable fails the
whole corpus loud (every scenario recorded red, `endpoint_unreachable`, no
skip). `--scenario-cmd <path>` overrides the per-scenario execution command
(used by the hermetic tests in
the removed `sf-eval` crate
to exercise the aggregation/exit-code/failing-stage/enumeration/unreachable-
endpoint behaviour without a live model or database — see
the removed `sf-eval` crate
for the driver).

Nothing schedules this invocation. The nightly GitHub Actions workflow that did
is retired (docs/eval-design.md, "Tier 2").

## Glossary

- **Turn** — one completed gardening step (the loop has 9 per pass). The headline
  cost metric every runner reports; not specific to any one scenario.
- **Acceptance bar** — the set of graders, with thresholds, that must pass for a
  scenario to count as "the user got what they expected."
- **Rung** — one grader in a scenario's acceptance bar.
