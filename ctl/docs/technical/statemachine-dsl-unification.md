# One state machine: unifying agent flows and CI workflows

The intended shared transition model is documented here; current parity and
known flow-engine discrepancies are tracked in the [Astra implementation
status](../architecture-status.md). Until parity is proven, do not treat the
standalone executor and persisted workctl path as interchangeable.

**Status: adopted 2026-08-22, and most of it shipped since.** Written
2026-08-21, accepted with [`multimaster-forge.md`](multimaster-forge.md) —
which decides *where* state lives, where this decides *what drives it*.
Groups E3 and E7 proceed on this basis. **Read
[`../architecture.md`](../architecture.md) for the current description**,
specifically its [Flow control](../architecture.md#flow-control) and
[CI and review](../architecture.md#ci-and-review) sections — most of phases 1
through 3 below have landed: the single condition evaluator (phase 1, still in
`forge-core` re-exported from `forge-flow` — see
[Consolidation](#8-consolidation)); the outcome model and `run` steps, with
`ci_command` desugaring into a one-step flow (phase 2); and scheduled mode —
`needs:`, the DAG scheduler, the lint against mixing it with `goto`/`branches`,
`runs-on` labels, and `check-merge-ready` reading per-step conclusions (phase
3). Phase 5 (workctl driving the shared engine) has also landed:
`workctl`'s `flow_engine` calls `forge_flow::run_to_completion` rather than
running its own loop. Phase 4, the Actions-shaped surface, is **partial**: the
third-party `uses:` shim table exists (`forge_flow::parse::action_shim` —
`actions/checkout` and `actions/cache`/`Swatinem/rust-cache` as no-ops,
`setup-*`/`dtolnay/rust-toolchain` checked against the image, `rustsec/audit-check`
mapped to `cargo audit`, anything else a hard parse-time error) and is usable
both from a native flow step's own `uses:` key and from `forgectl ci lint`/`ci
import`, which do exist and do read a real `.github/workflows/*.yml` file. But
the importer still reports several Actions constructs — `strategy`/`matrix`
(no expansion), per-step `timeout-minutes`, `services`, job-level `needs`, a
`runs-on` array, top-level `env`/`permissions` — as unsupported rather than
mapping them, even though a *native* `run:` step written directly against the
flow YAML already has `timeout-minutes`/`env`/`container`/`working-directory`
fields of its own; closing that gap is the importer catching up to what the
step type can already express, not new step-type work. What is honestly still
wholly unbuilt: phase 1's own leftover, deleting the dead `FlowExecutor`
struct (see the diagram at the end of
[Flow control](../architecture.md#flow-control) in the main document); and
phase 6, moving flow definitions out of the database and into files under
`.forgectl/flows/` — `workctl flow register` still copies YAML into the plan
store's local sidecar, as it always did. Questions that gated later work are
answered under [Decisions at adoption](#decisions-at-adoption).

## Summary

### Actions-shaped run vocabulary

The YAML surface intentionally borrows familiar GitHub Actions spellings, but
it is **Actions-shaped, not Actions-compatible**. The contract is exactly what
`forge_flow::parse_flow_yaml` accepts: `env`, `working-directory`, `shell`,
`timeout-minutes`, `container`, `needs`, `runs-on`, `if`, and
`strategy.matrix` on a run step. `on: push`, `pull_request`, and
`workflow_dispatch` map respectively to a changing branch SHA, being on a
feature branch, and an explicit run. Other events and unknown keys are parse
errors; they are never ignored. Matrix variants are expanded while parsing, so
the resulting plan is inspectable before anything is scheduled.

`workctl` already has a YAML state-machine DSL — flows: steps, routing on a
step's result, variables, nested references, budgets, versioning, human
feedback, agent-driven rewriting. The multimaster proposal added a second,
Actions-shaped YAML for CI jobs. Two state machines with overlapping vocabulary
is the outcome to avoid.

The proposal is to **adopt the flow DSL as the single runtime state machine
for both binaries**, extended in exactly one dimension: a step may be a
deterministic **command** as well as an inference **prompt**. Everything else
the flow machinery already does — routing, persistence of executions,
governance, versioning, feedback — then applies to CI for free, and the
Actions-shaped CI design collapses into "a flow whose steps are all `run`
steps, scheduled as a DAG."

What stays different is not the DSL but **who may execute which step kind**:
`forgectl` stays inference-agnostic and runs only deterministic steps;
`workctl` runs both. The engine is shared; the executors are not.

## What exists today

Three implementations of one idea, two of them unused or stale:

| Where | What | Status |
|---|---|---|
| `forge_core::Database::flow_*` + `workctl/src/flow_engine.rs` | the production path: persisted `FlowExecution`, `flow_start`/`flow_advance`, nested `@skill:` runs, budget, spin-check, versioning, feedback, `--apply-to` | live |
| `crates/flow` (`FlowExecutor`, `parse_flow_yaml`, `conditions.rs`) | the parser is used; `FlowExecutor` is still dead code. The second condition evaluator is gone — `conditions.rs` re-exports `forge-core`'s | half-consolidated |
| `forge-ci` + `ci_command` string | CI is one shell string, run on the branch, exit code → green | live, but not a state machine at all |

The condition language *was* implemented twice, and both copies shared the same
precedence bug (`==` matched before `&&`/`||` and before a leading `!`, so the
documented compound example misparsed). That bug was itself the argument for one
engine, and `flow-condition-precedence` has since closed it — see
[Consolidation](#8-consolidation) for the direction the single evaluator ended
up going, which is the opposite of what this document first proposed.

The current schema, for reference:

```yaml
name: feature-intake
vendor: claude            # optional default when nest-run as @skill:
steps:
  - id: classify
    prompt: "Classify. Reply with JSON {\"novel\": true}"
    expect: json          # json | text
    branches:
      - condition: .novel == true
        goto: deep-research
    default: quick-triage
    output: classification
```

Per-execution state: `current_step`, `variables`, `executed[]` (step, response,
parsed, variables), `done`, plus `budget`/`spend`/`spin_check`/`halted`,
`feedback`, and the `apply_to` rewrite fields. That record — not the YAML — is
the actual state machine, and it is already most of what a CI run needs.

## Proposal

### 1. A step has a kind

```yaml
steps:
  - id: classify          # kind: prompt (the default; today's step, unchanged)
    prompt: "..."
    expect: json
    output: classification

  - id: test              # kind: run — new
    run: cargo test --workspace
    env: { RUST_BACKTRACE: "1" }
    working-directory: .
    timeout-minutes: 20
    runs-on: [linux, docker]
    needs: [build]

  - id: review            # kind: flow — new, the explicit form of @skill:
    flow: code-review
    with: { diff: "${steps.test.outputs.diff}" }
```

| Kind | Executor | Lives in | Deterministic |
|---|---|---|---|
| `prompt` | `forge-agent` (vendor subprocess) | `workctl` | no |
| `run` | `forge-ci` / `forgectl ci-exec` (sandbox container) | `forgectl` | yes |
| `flow` | the engine itself (nested execution) | both | as its steps |

`kind:` is inferred from which key is present (`prompt:` / `run:` / `flow:`);
writing it explicitly is allowed and linted for agreement. A step with more
than one of those keys is a parse error.

`run:` accepts a string or a list of strings — a list is executed sequentially
in one container, fail-fast. That is what lets an Actions job's `steps:` list
(when every step is `run:`) collapse to one flow step without loss.

### 2. Every step yields an outcome; routing reads the outcome

Today routing evaluates conditions against the parsed JSON reply. Generalize:
every step produces an **outcome object**, and conditions evaluate against it.

| Kind | Outcome |
|---|---|
| `prompt` | the parsed reply (as today) when `expect: json`; `{text}` when `expect: text` — plus `vendor`, `tokens`, `usd`, `duration` |
| `run` | `{success, exit_code, stdout, stderr, json?, duration}` — `json` populated when stdout parses and the step says `expect: json` |
| `flow` | the nested execution's final outcome |

`branches`/`default`/`goto` work unchanged on top of this. Two additions:

- **`if:`** on a step — a condition over the *previous* outcome (or, in DAG
  mode, over the outcomes of its `needs`); false ⇒ the step is recorded as
  `skipped`, not run. This is the Actions idiom and it is the one routing form
  a static DAG needs.
- **`success()` / `failure()` / `always()`** as condition functions over the
  upstream outcome, so `if: always()` cleanup steps and `if: failure()` triage
  steps read the way agents expect.

The `.field == value` mini-language stays, with its precedence fixed, and
becomes the single condition evaluator (see "Consolidation").

#### Output binding, visit limits and the CI wait

Three constructs landed in `workctl-step-output-binding-max-visits-ci-event-wait`.
Each is checked when the flow is read, so a flow that could never behave is
refused at `workctl flow register`.

- **`{{steps.<id>.output}}`** in a `prompt:` reads the output of the most recent
  visit of step `<id>` in the same execution. A `run:` step's output is its
  stdout, bounded by the run-output limit. A `wait:` step, and a prompt step that
  replied JSON, give the outcome object as compact JSON. A text reply is given as
  it came. The parser refuses an id the flow does not have and any other
  `{{steps.…}}` spelling. At run time a reference to a step that has not run in
  this execution stops the step and names it. The harness binds these last,
  after `@skill:` and `{{feature.*}}`, so output that contains `{{` or `@skill:`
  reaches the agent as text. A `run:` command may not use them.
- **`max_visits: N`** on a routed step. The visit after the Nth does not run the
  step: the flow ends and records the execution's `outcome`, the step's
  `max_visits_outcome:` or else `<id>-max-visits`. `workctl work` and
  `workctl flow auto` report that end as a failed run, so it is never synced.
  `N` is at least 1. A scheduled flow refuses it, since a scheduled step runs once.
- **`wait: ci`** with a required `timeout-minutes:`. The step blocks until the
  plan store records a CI verdict for the feature's branch head, or the timeout
  passes. Its outcome is `{result, success, sha, waited_seconds, ci_output}`
  with `result` one of `green`, `red`, `interrupted`, `timeout`, and `success`
  true only for `green`, so `.result == timeout` and `.success == false` both
  route. It reads the plan store from disk and records the wait's start under the
  step's invocation key before the first poll, so a restarted workctl resumes the
  original deadline and a recorded result is not waited for twice. It needs a
  feature (`workctl work --feature`). `forgectl run-ci` is what records the
  verdict. The wait observes it and never starts one.

A third engine fact came with these: `run:` and `wait:` steps are executed by one
module, `workctl/src/tool_step.rs`, for `flow auto`, `workctl work` and the
parallel batch. `workctl work` ran no `run:` step before this, and sent the step's
empty prompt to the agent.

### 3. Two scheduling modes, one engine

A flow is either **routed** or **scheduled**:

- **Routed** — today's model. Steps form a path; `goto`/`branches`/`default`
  pick the next step; one step runs at a time. Natural for agent flows, whose
  next step depends on what the model just said.
- **Scheduled** — steps declare `needs:`; the engine runs the resulting DAG,
  fanning independent steps out in parallel (and, under multimaster, across
  nodes via the `ci-worker` pull loop). Natural for CI, whose shape is known
  before it starts.

The engine is the same; the scheduler is a policy over the same execution
record. **v1 lints a flow that uses both `needs` and `goto`/`branches`** rather
than defining mixed semantics — a scheduled flow may still use `if:` to skip
steps, which covers the real cases (skip deploy if tests failed, run cleanup
always). Mixed mode is an open question, not a v1 feature.

A routed flow is, formally, the scheduled flow where every step `needs` the one
before it. That is what makes "one engine" true rather than aspirational.

### 4. The execution record is the state machine

Adopt the conventional two-level status model per step and per execution:

- `status ∈ {queued, in_progress, completed}`
- `conclusion ∈ {success, failure, cancelled, skipped, timed_out, halted}`

`halted` carries today's `HaltReason` (`BudgetExhausted`, `JudgedStalled`).
`flow_advance` keeps writing `executed[]`; each entry gains `status`,
`conclusion`, `started_at`, `finished_at`, `node` (which host ran it). That is
enough for `check-merge-ready` to ask "did every *required* run step at this
SHA conclude `success`?" — the generalization of `ci_checks_green` and
`ci_head_sha` to per-step results keyed by (sha, workflow hash, image digest),
and the hook for GitHub-style required checks named in project config.

Where this record lives is the multimaster document's concern: in-progress
state in per-node `refs/forge/<node-id>/*`, conclusions in the plan repo, step logs as JSONL on
the executing node.

### 5. Governance, versioning, feedback apply to both

Nothing new to build — this is the payoff of unifying:

| Mechanism | Prompt steps | Run steps |
|---|---|---|
| Budget | tokens / USD (as today) | wall-clock and step count; `timeout-minutes` per step |
| Spin-check | model-judged progress (as today) | not applicable (deterministic); linted as a no-op |
| Versioning, approve/rollback | as today | a CI workflow gets the same draft/live/superseded lifecycle |
| Human feedback | as today | "this CI run was a false red" becomes recordable |
| `--apply-to` rewriting | as today | an agent can propose a CI workflow revision as a draft |

### 6. Actions-shaped, explicitly not Actions-compatible

`run` steps borrow GitHub Actions vocabulary because every agent and human
already knows it: `run`, `env`, `working-directory`, `shell`, `timeout-minutes`,
`needs`, `runs-on` (labels, matched against the capabilities a node reports
via the `peer-status` probe), `container`, `if`, `strategy.matrix`. The three things that make
full compatibility brutal are handled by *not* attempting them:

- **Third-party `uses:`** — no marketplace runtime. A small shim table
  (`actions/checkout` → no-op, the worktree is already mounted; `setup-*` and
  `*/rust-toolchain` → "image must provide it", checked; `*/cache` → no-op;
  `rustsec/audit-check` → `run: cargo audit`). Anything else is a **hard
  parse-time error** with file:line, never a silent skip. A repo that truly
  needs marketplace actions runs `act` as a `run:` step inside an image that
  has it — zero integration work, and forgectl stays the scheduler.
- **Caches** — the sandbox image caches toolchains; a per-node, per-repo cache
  directory bind-mounted into the container caches build artifacts. No
  key/restore-key protocol; cross-node cache sync is a non-goal.
- **Secrets** — env forwarding from the operator's allowlist, exactly as the
  sandbox does today. `${{ secrets.X }}` maps to "env `X` from the allowlist";
  not in the allowlist ⇒ parse-time failure. Nothing is stored.

`forgectl ci lint` reports every construct a file uses that the engine will not
run, with the shim or rewrite for each. `forgectl ci import .github/workflows/x.yml`
emits the equivalent flow, or the list of reasons it can't. Partial support is
only a trap when it is silent.

Honest consequence for this repository: its own `ci.yml` uses four third-party
actions (`checkout`, `dtolnay/rust-toolchain`, `Swatinem/rust-cache`,
`rustsec/audit-check`). Under forgectl it becomes image-provided toolchain +
`run:` lines. That is a feature — the file becomes ours. Since
`ctl-remove-gh-actions` forgectl is the only CI: `ci.yml` is deleted and its
checks live in `.forgectl.yaml`'s `ci.command`.

### 7. Definitions live in the repo, not the database

Today `workctl flow register` copies YAML into the database and versions it
there. Once the plan is a git repo ([`multimaster-forge.md`](multimaster-forge.md)),
the natural home for flow definitions is **files in the code repo**,
`.forgectl/flows/<id>.yaml`, discovered rather than registered:

- versions = git history; `approve`/`rollback` = moving a ref or reverting a
  commit; `Pending` = a draft file (`.forgectl/flows/drafts/<id>.yaml`) or a
  branch; `--apply-to` writes a file and commits.
- CI workflows and agent flows sit side by side in one directory, in one
  schema, reviewed in the same diffs as the code they test.
- `@skill:<id>` and `flow: <id>` resolve by file name; the current registry
  table becomes a cache at most.

`flow register` survives as "validate and commit this file." This is the one
part of the proposal that depends on the multimaster work landing first; until
then the database registry stays and the engine reads from it.

### 8. Consolidation

One engine means deleting two of the three implementations:

- The condition evaluator has already landed, in **`forge-core`** rather than
  in `forge-flow` as this section originally proposed. The direction was
  decided by which copy production calls: `Database::flow_advance`
  (`crates/core/src/db.rs`) routes through `crate::dag::evaluate_condition_on`,
  so the `forge-core` copy is the one every real flow has always used, and the
  `forge-flow` copy was the one with the tests on it. Moving the evaluator out
  of `forge-core` would have made the crate that owns flow persistence depend
  on `forge-flow`; re-exporting into `forge-flow` cost one line
  (`pub use forge_core::evaluate_condition;`) and left the dependency arrow
  pointing the way it already did. `forge-flow` keeps the YAML surface, and
  `parse_flow_yaml` refuses a branch condition the evaluator cannot read.
- `forge-flow` still becomes the canonical crate for the rest: types, parser,
  the pure state-machine step function; the dead `FlowExecutor` goes. Whether
  the evaluator then follows it across, or `forge-core` keeps depending on
  `forge-flow` the other way round, is a question for the phase that moves the
  step function — not one this phase had to answer.
- Executors are traits implemented where the I/O lives: `RunExecutor` in
  `forge-ci` (used by `forgectl ci-exec`), `PromptExecutor` in `forge-agent`
  (used by `workctl`). The engine asks "can you run this step kind?" and
  `forgectl` answers no for `prompt` — which is how the inference-agnostic
  boundary in `architecture.md` survives a shared engine.
- One template syntax for interpolation. Today there are two (`${name}` in the
  dead executor, `{{feature.*}}`/`{{target.*}}` in the live path). Pick one;
  the open question below is whether it should be the Actions `${{ }}` form.

## Phasing

Each phase is independently useful and leaves the tree green.

1. **Consolidate.** *Evaluator half done.* Single evaluator, precedence fixed
   and truth-table tested through `flow_advance` — it lives in `forge-core`
   with `forge-flow` re-exporting it, for the reason under Consolidation above.
   Closed `flow-condition-precedence` and the duplicate-evaluator half of
   `remove-duplicate-stale-core-methods`. The rest of the phase — removing the
   dead `FlowExecutor` — is still open. No schema change.
2. **Outcome model + `run` steps.** `RunExecutor` in `forge-ci`; `forgectl ci-exec`
   runs a single `run` step; `ci_command` desugars to a one-step flow. `if:`,
   `success()/failure()/always()`, per-step status/conclusion on the record.
3. **Scheduled mode.** `needs:` + DAG scheduler in the engine; the lint that
   forbids mixing with `goto`; `runs-on` labels. `check-merge-ready` reads
   per-step conclusions at the SHA; required checks in project config.
4. **Actions-shaped surface.** `env`/`working-directory`/`shell`/
   `timeout-minutes`/`container`/`strategy.matrix`; shim table; `forgectl ci lint`
   and `forgectl ci import`; this repo's `ci.yml` converted as the first fixture.
5. **workctl on the shared engine.** `flow_engine.rs` becomes a thin driver
   over `forge-flow` with the `PromptExecutor` plugged in; governance and
   rewriting unchanged from the user's side.
6. **Definitions as files.** After multimaster phase 1 lands: discovery from
   `.forgectl/flows/`, versioning via git, registry demoted to a cache.

## Decisions at adoption

Adopted 2026-08-22.

1. **Expression language. — Adopt the Actions `${{ }}` subset.** It unifies the
   two template syntaxes that exist today and is the one language agents already
   write without being taught. It is a breaking change to every existing flow
   file, so it lands with a converter and a format version, not as a flag day:
   `.field == value` files keep parsing at their declared version. Deciding this
   now rather than later is the point — the longer both syntaxes ship, the more
   files the converter has to handle.

2. **Mixed routed/scheduled flows. — Forbidden in v1, and likely permanently.**
   The plausible mixed case, a DAG whose leaf is a routed triage loop, is
   already expressible as a `flow:` step. Reopen only if a case appears that
   nesting cannot express.

3. **Matrix expansion. — At parse time.** Expanding into N visible steps is
   easier to lint, easier to persist, and easier to read in a failure report.
   Compactness is not worth costing legibility at exactly the moment someone is
   debugging.

4. **Retries. — A `retries:` field with per-kind defaults.** `prompt` steps
   default to one retry (an unparseable reply is usually transient), `run` steps
   to zero (a failing command is usually not). An explicit routed loop stays
   available for anything more elaborate.

5. **Required checks granularity. — An explicit list by `flow/step`.** The
   safest of the three and the only one that survives a flow being split.

6. **Which binary grows `flow` commands? — Split by audience.** `forgectl ci
   run`/`lint`/`import` are forgectl's; the agent-facing `flow
   start`/`advance`/`auto` stay in workctl. The registry commands resolve
   themselves once definitions are files, at which point `list`/`show`/`versions`
   are `ls` and `git log`.

## Non-goals

- GitHub Actions compatibility as a promise. The grammar is borrowed; the
  contract is "what `forgectl ci lint` accepts."
- Replacing `workctl`'s vendor layer, sandboxing, or supervision. Those are
  executors and drivers, unchanged by a shared state machine.
- A visual workflow editor, or a second DSL for "simple" cases. `ci_command`
  remains the simple case, desugared.
- Cross-repo flows. A flow runs within one repo's plan, like everything else.
