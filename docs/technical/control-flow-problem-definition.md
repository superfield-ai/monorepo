# Control flow for CI, agent graphs and runbooks: the problem definition

**Status: proposal, 2026-10-09.** Nothing here is decided. This document
defines the problem a control-flow language for this workspace has to solve,
records what has already been tried and why each attempt fell short, and
states the requirements and constraints any solution must meet. It decides
no syntax and no engine. Companions:
[`statemachine-dsl-unification.md`](statemachine-dsl-unification.md) (the
adopted single-state-machine decision this document re-examines),
[`daemon.md`](daemon.md) (what flowd will and will not do),
[`multimaster-forge.md`](multimaster-forge.md) (where state lives),
[`store-formats.md`](store-formats.md) (which format for which state), and
the Astra review's
[workflow engine chapter](../code-reivew/20260917-134455-astra/04-workflow-engine-and-schema.md)
(the most recent outside reading of the same code).

Two constraints are fixed before the problem is stated, because they rule out
whole families of answers:

- **Everything that executes is compiled, type-safe, memory-safe Rust.** No
  embedded scripting runtime, no interpreted workflow language, no host
  JavaScript or Python. A language that executes is a language this
  workspace has to ship, sandbox, version and audit; the only one it is
  willing to do that for is the one it is already written in.
- **GitHub Actions compatibility is not a goal.** An Actions file is an input
  a converter rewrites into whatever this workspace adopts. The converter can
  be lossy and can refuse. Compatibility stops being a constraint on the
  language and becomes a feature of one tool.

## Summary

The workspace has one YAML flow language and asks it to do three jobs: CI
pipelines, agent orchestration, and — not yet, but next — operator runbooks.
Those three jobs want different things from a language, and the current
YAML has been quietly growing control logic to serve the second one. That
growth is the failure mode every workflow DSL in the field has hit, and this
workspace has already paid for it once (two condition evaluators, one shared
precedence bug).

The problem, stated once: **find the smallest declarative surface, executed
by closed Rust strategies, that covers all three use cases without either
becoming a programming language or forcing control logic into prose.** The
two constraints above remove the escape hatches other projects used (embed a
scripting language; defer to Actions). What is left is a narrower and more
honest design space, described in [What a solution may be](#what-a-solution-may-be).

## The three use cases

Each row is a requirement the language must satisfy for that use case, or a
property it must preserve. "Steer" means delivering new information to a
step after it has started.

| Property | CI pipeline | Agent graph | Runbook |
|---|---|---|---|
| Author | a developer, once; agents on import | an agent or operator; agents rewrite it (`meta-improve`) | an operator, rarely |
| Executor | forgectl / `ci-exec`, run steps only | workctl, prompt and run steps | workctl or an operator at a terminal, interleaved |
| Step duration | seconds to minutes | minutes to hours | minutes to days; may span a daemon restart |
| Determinism | fully, given the same tree | per step: no; per transition: must be | per step: no (a human did it); per transition: must be |
| Concurrency | DAG fan-out of jobs | fan-out of workers, race, supervise | mostly sequential; occasional fan-out |
| Loops | none | retry, resume, supervise | retry; "wait until condition" |
| Steer a running step | never | yes: a worker needs correction mid-task | yes: an operator reports a step done, or done differently |
| Human in the loop | none | none by design (see `no-human-in-the-loop`) | by definition; the human *is* a step |
| Authority sealed before the step starts | required (flowd `Bound`) | required | required for automated steps; operator steps carry the operator's own authority |
| Resumable after crash | rerun the job | must resume the execution, not restart | must resume; a half-done rotation cannot be re-run from the top |
| Observable while running | exit code at the end is enough | progress is needed for supervision | progress is the product |
| Record of what happened | per-job receipts for the merge gate | per-step record for the ledger | an audit trail an operator can read a week later |

Three observations fall out of the table.

1. **CI needs the least.** A DAG of run steps with sealed authority and a
   receipt per job. Every property in the CI column is one the existing
   scheduled mode already has or that the Astra review already specified.
   CI is not where the language is under pressure.
2. **Agent graphs and runbooks share their hard requirements.** Long steps,
   resumption after restart, steering a running step, and an event-grained
   record. The difference is who performs a step, not how the execution is
   driven. A runbook is an agent graph where some steps are performed by an
   operator and reported, not run.
3. **No column wants control logic in the file.** CI wants a DAG. Agent
   graphs want retry, fan-out, race and supervise, which are a closed set.
   Runbooks want sequence, wait-until and retry. Nothing in the table asks
   for a loop an author writes.

## What the current language is, formally

`crates/flow` executes a **macro-dataflow task graph**. A step reads all of
its input before it starts (the templated prompt or command) and emits all
of its output when it exits (`response`, `output` variable, exit code).
Steps connect by `needs:` (a DAG) or by `goto`/`branches` (a routed chain).
Execution state is the snapshot `FlowState { current_step, variables,
executed[], done }`.

That model buys four properties, and the workspace relies on every one:

1. **Determinism of transitions.** Given deterministic steps the result is a
   function of the inputs.
2. **Trivial resume.** State is "which steps finished, with what outputs."
3. **Static scheduling.** `Scheduler::ready()` is a topological question.
4. **Sealable authority.** A step's inputs are closed before it starts, so
   its capability set can be resolved and sealed before it starts. flowd's
   `Bound` is this property made into a type.

Steering a running step breaks all four at once, and this is a theorem, not
an engineering gap. A step that reads after it starts consumes a stream, not
a scalar. A supervisor that acts on a worker's partial output and on time is
a nondeterministic merge, which a Kahn network cannot express
(Brock–Ackerman). Once a merge exists, resume is replaying a log of
messages, scheduling is a runtime rather than a sort, and a step's inputs
are no longer closed at start.

There is a second limit below the language. A prompt step is one vendor
process invocation (`claude -p`, `codex exec`) that reads stdin once and
emits on exit. Nothing can be delivered inside one inference call. The
boundaries that exist are: per tool call (vendor hooks), per turn (vendor
session resume), per step (this language, as retry), per execution (kill).
Any steering design is a choice among those four.

The resolution the workspace has already found, in principle, is to keep
the language a task graph and move the merge into the executor. The
executor is Rust. Rust is where nondeterminism, time and `select` belong.
The language declares topology and authority; the executor owns every
loop. That resolution is restated as requirements below.

## What has been tried, and what each attempt taught

The order is chronological. Each entry names the artefact that still exists,
so the lesson can be checked against it rather than remembered.

### Control flow in prose: the superfield-workflow plugin

`~/superfield/prompts` (installed as the `superfield-workflow` plugin) drove
the loop before forgectl existed. Its control flow was markdown command
files, a bash `scripts/auto/` library, and a small TypeScript helper, with
the plan held in GitHub issues and the PR as the unit of work. The
coordinator read the procedure and improvised its execution.

What failed: every "is this ready" question was an LLM call over GitHub API
output; the loop's state was spread across issue labels and a cached
`github-snapshot.json`; a procedure written in prose ran differently each
time. `architecture.md`'s "Why forgectl instead of `gh`?" is the retirement
notice. The lesson: **readiness, ordering and claims must be computable
without a model call, and control flow written in natural language is not
control flow.** forgectl is that lesson. The plugin surfaces survive only as
the `plugin-loop-stopgap`, below.

### Two condition evaluators, one precedence bug

The flow condition language (`==`, `&&`, `||`, `!`) was implemented twice,
in `forge-core` and in `crates/flow/src/conditions.rs`, and both copies
parsed `==` before `&&`/`||` and before a leading `!`, so the documented
compound example misparsed. `flow-condition-precedence` closed it; one copy
now re-exports the other.

The lesson is the one every YAML workflow language learns: **an expression
grammar inside a configuration format is a programming language with no
tooling.** It was written twice because it looked small. Argo, Helm and
GitHub Actions all grew the same grammar for the same reason and all of
them regret it. The grammar exists today only to route on a model's
classification. A lookup table does that with no grammar at all.

### Two engines for one cycle

`workctl` had a hand-rolled flow loop beside `crates/flow`'s
`run_to_completion`. The loop is retired (left commented out, by name, in
`workctl/src/flow_engine.rs`). `FlowExecutor` in `crates/flow/src/executor.rs`
is still dead code, kept because its test is the proof that routed and
scheduled modes share one scheduler. `architecture-status.md` records that
the two surviving paths still disagree: the public executor refuses a routed
loop back to a completed step and the persisted path accepts it, and a
skipped conditional step can end a scheduled flow before an `always()`
cleanup step runs.

The lesson: **one transition function, pure, in one crate, with every driver
calling it.** The Astra review's `forge-flow-model` recommendation is this
lesson. Two drivers over one data model still produced two behaviours
because the transition lived in the drivers.

### A supervisor that conflated two loops

`forge-supervisor` spawned `forgectl auto-loop` as a child process and
restarted it with backoff. It was retired by `workctl-continuous-loop`
because it put process supervision and work selection in one loop, so a
deterministic refusal (a missing grant, a real merge conflict) was counted
as a crash and retried five times. `architecture.md`'s "Retired:
supervising `forgectl auto-loop` as a child process" keeps the history.

The lesson: **a refusal is not a failure, and the executor must know the
difference.** Any step outcome model needs a conclusion that means "ran,
said no, and retrying identically cannot change the answer." The current
`StepConclusion` has `Failure` and `Cancelled` but no `Refused`.

### The plugin-loop stopgap

The loop that actually drives this repository's unattended work is still
the vendor plugin's `demo-loop` skill: one bounded turn per OS-scheduler
invocation, serial, against forgectl primitives. `workctl run` is real but
not yet dogfooded here, because `workctl-resumable-workers` (durable
claim/execution correspondence across a supervisor restart) has not landed.

The lesson is about resumption: **the production loop is blocked on exactly
the property the language's snapshot-shaped state makes hard.** An
execution that can be resumed after the driver restarts needs a record of
what was in flight, not only of what finished. A snapshot cannot say "step
3 was issued and no reply came back."

### Actions-shaped, half-mapped

`forgectl ci import` reads a real `.github/workflows/*.yml` and maps
`actions/checkout`, caches and toolchain setup, while reporting `strategy`,
`services`, job-level `needs`, `timeout-minutes` and top-level
`env`/`permissions` as unsupported, although the native `run` step has most
of those fields already. `ci.workflow` executes sequentially inside one slot
as a stated interim, and the Astra review warns that silently parallelising
existing lists would break build-then-test filesystem semantics.

The lesson: **borrowing a vocabulary is not borrowing a semantics.**
Actions' `needs` is between jobs with separate workspaces; the native one
was between steps in a shared checkout. Naming them the same thing cost an
interim restriction and a review finding. Dropping compatibility as a goal
removes the incentive to borrow spellings whose meaning does not transfer.

### An execution bound to a definition that can change under it

`architecture-status.md`, "Flow definitions need immutable execution
binding": a persisted execution names a flow and resolves prompts from the
flow's *current* live version, so `meta-improve` applying a rewrite changes
an execution already in flight.

The lesson: **the record of an execution must be self-contained.** Every
input a transition read must be in the record, or the record cannot be
replayed and the execution cannot be audited. This is also the store lesson
the plan paid for three times with `SCHEMA_VERSION`: a record whose meaning
depends on something outside it is a record that will be lost.

## Prior art, mapped to the three use cases

Only the systems whose lesson transfers under the two constraints.

| System | Use case | What transfers | What does not |
|---|---|---|---|
| Make, Tekton, Argo Workflows, Actions | CI | a DAG of jobs with artefacts between them is sufficient for CI | Argo's `withItems` and template recursion: the DSL became Turing-complete by accident |
| Kubernetes controllers | all three | config is desired state; every loop is a closed, tested controller in a compiled language; users pick a controller and set scalar parameters | its escape hatch (write an operator) is a code change, which here is a plan feature, not a user action |
| Erlang/OTP supervision | agent graphs | a supervisor is a restart *policy* (`one_for_one`, `max_restarts`), not a thinking process; children are opaque | OTP steers via `gen_server` callbacks, which is user code; here the judgment is a prompt step |
| Temporal, Cadence, Durable Functions | agent graphs, runbooks | durable execution over an event log; `Signal` is steering; replay is a fold; activities are opaque and only cancellable | workflows are user code in a host language, which the Rust constraint forbids |
| Pregel / BSP, LangGraph | agent graphs | messages are delivered between supersteps, never inside one; the engine owns the barrier | — |
| Blackboard systems, Linda | agent graphs | shared state works only with one writer per record and append-only records | free-form shared mutable state: stale reads and conflicts |
| Rundeck, Ansible, AWS Step Functions `waitForTaskToken` | runbooks | an operator-performed step is an ordinary step whose completion arrives as an external event; wait-until is a timer plus a condition | Ansible's Jinja-in-YAML: the expression-grammar failure again |
| WS-BPEL | cautionary | `receive`/`pick`/`onMessage`/correlation sets in a workflow language produced an actor language nobody could write | — |
| Starlark, Dhall, CUE | rejected | "logic, but total and hermetic" is the honest middle ground | each is a second language to ship, which the Rust constraint forbids |

The field converged on two shapes. CI stayed declarative DAGs. Agent and
durable orchestration moved to code over an event log. Under the Rust
constraint the second shape is not available as user code. The Kubernetes
and OTP rows show it does not need to be: **the code is the executor's,
closed, and the user supplies data.**

## What a solution may be

This section narrows the design space without choosing within it.

### Three layers, three languages

Every flow file today mixes three kinds of content:

| Layer | Examples | What its language needs |
|---|---|---|
| **Plan**: what exists, who may do what | steps, `needs`, images, grants, budgets, mailbox topology | static, diffable, inspectable before run, sealable |
| **Logic**: what happens next | `branches`, `condition`, `goto`, retry, fan-out, supervise | real control flow, loops, reaction to events |
| **Behaviour**: what an agent should do | the prompt bodies | natural language, versioned |

YAML is the right language for the plan layer. It is the wrong language for
the logic layer, and the precedence bug is the receipt. Prompts are
tolerable in YAML and better as referenced files. The logic layer is the
whole problem, and under the constraints it has exactly one home: **closed
Rust strategies whose parameters are scalars and tables in the plan layer.**

### The executor is a reducer

`run_to_completion` is already a reducer with one event (`StepReplied`) and
one command (`RunStep`), with the doing interleaved into the deciding. The
generalisation is to separate them:

```rust
fn reduce(flow: &Flow, state: ExecState, event: Event) -> (ExecState, Vec<Command>);
```

with events such as `StepFinished`, `ChildFinished`, `Timer`, `Feedback`,
`OperatorReported`, `Cancelled`, and commands such as `RunStep` (one sealed
flowd request, optionally resuming a vendor session), `Kill`, `StartChild`,
`SetTimer`, `Halt`, `Done`. The engine is the only impure part: pop a
command, perform it, append the event, reduce, persist. Its `select` over
flowd replies, timers and operator input is the single nondeterministic
point, serialised into the log. Everything after the log is a fold.

This is the shape that satisfies every hard row of the use-case table at
once. Resume is replay. Steering is `Kill` plus a resumed `RunStep`, at the
vendor's turn boundary. An operator's runbook step is a `RunStep` whose
reply arrives as `OperatorReported`. Supervision is a strategy that emits a
judgment prompt on each worker `StepFinished` and acts on its closed JSON
verdict. Spin-check, human feedback and `@skill:` nesting all become
ordinary events rather than hooks beside the loop. The nondeterministic
merge that the theory section says a task graph cannot hold lives in the
engine, logged, where it can.

Every closed strategy — `once`, `retry`, `fan-out`, `pipeline`, `race`,
`supervise`, `wait-until` — is one reducer, and reducers compose by
delegation, as OTP supervision trees and Elm's nested `update` do. A seventh
strategy is a feature in the plan, built, tested and promoted like any
other. That is the Kubernetes escape hatch, and in a repository that
dogfoods its own executor it is the right one.

### The record is a log

The execution record becomes an append-only event log per execution
(`events.jsonl`, matching `store-formats.md`), with today's `executed[]` as
a projection that `check-merge-ready` keeps reading. The log pins every
input a transition read, which closes the immutable-binding gap. It records
what was in flight, which closes the resumable-workers gap. The one hard
operational decision it forces is at-least-once reissue of a command whose
reply never arrived; for a prompt step the mitigation is resuming the
session the lost attempt opened.

### What flowd sees

Nothing new. Each `RunStep` carries a `BoundRequest` computed by closed Rust
from the static plan and the current state, and can only name a step the
plan declares. The set of steps flowd can ever be asked to run is finite
before the execution starts. Rice's theorem never applies because nothing
above the engine is Turing-complete. `daemon.md`'s non-goals are untouched.

## Requirements

A solution is acceptable when it meets all of these. Each is traceable to a
row of the use-case table or to a lesson above.

- **R1. No author-written control flow.** The plan layer contains no
  expressions, no loops and no conditionals an author writes. Routing on a
  step's reply is a table lookup. (Lessons: prose control flow; two
  evaluators.)
- **R2. Closed strategies.** Every loop the executor can run is a named Rust
  strategy with a schema of scalar and table parameters. Adding one is a
  plan feature. (Prior art: Kubernetes, OTP.)
- **R3. One pure transition function.** Routed, scheduled, nested, supervised
  and runbook executions are driven by one `reduce` in one crate with no
  dependency on persistence, processes or vendors. (Lesson: two engines;
  Astra `forge-flow-model`.)
- **R4. Event-grained, self-contained record.** An execution's record is an
  append-only log of every event, from which the state is a fold, and which
  pins every input a transition read. (Lessons: immutable binding;
  resumable workers; `SCHEMA_VERSION`.)
- **R5. Resume is replay.** After a driver or daemon restart the engine
  reconstructs in-flight commands from the log and reissues them under their
  original attempt key. (Use-case rows: resumable.)
- **R6. Steering at the turn boundary.** A running prompt step can be
  stopped and resumed with new input through the vendor's session resume,
  with loss bounded to one in-flight tool call. No mechanism may claim to
  deliver inside an inference call. (Theory section.)
- **R7. Authority sealed per step, before the step.** Every command the
  engine issues to flowd is a complete `BoundRequest` naming a step the
  plan declares. (Use-case rows: sealed; `daemon.md`.)
- **R8. A refusal is a conclusion.** The outcome model distinguishes a step
  that ran and deterministically said no from one that failed, and no
  strategy retries the former. (Lesson: forge-supervisor.)
- **R9. Operator steps are events.** A runbook step performed by a person is
  issued like any other and completed by an `OperatorReported` event carrying
  what was done. It is not an approval gate on automated work. (Use-case
  rows: human in the loop.)
- **R10. CI is the degenerate case.** A CI pipeline is a `fan-out` strategy
  over run steps with job-level workspaces and artefact digests, and needs
  nothing the other two use cases do not. The Astra review's job/step
  semantics are adopted unchanged. (Use-case table, observation 1.)
- **R11. Actions files are converted, not executed.** A converter emits a
  reviewable native plan and refuses what it cannot map, naming the
  construct. (Constraint 2; lesson: half-mapped.)
- **R12. Rust only.** No embedded or external language executes any part of
  a flow. (Constraint 1.)

## Non-goals

- A scripting or expression language of any kind, embedded or external.
  Rejected under R12; the reasoning that made it attractive (agent fluency,
  Temporal's ergonomics) is recorded above so it is not re-argued.
- GitHub Actions compatibility beyond the converter in R11.
- A status or observability endpoint on flowd. Progress for supervision
  comes from the execution log and the worker's own outputs, never from the
  daemon.
- Approval gates or "waiting on human" states for automated work. R9 covers
  runbooks; agent graphs stay unattended.
- Cross-node execution. Executions are node-local, as every execution store
  in `multimaster-forge.md` is. The log is replicable later if ever wanted.

## Open questions

These are the questions a design document must answer; this document only
names them.

1. **Session persistence inside the sandbox.** Vendor session resume needs
   the vendor's state directory to survive between invocations. That is one
   more mount in `SandboxConfig`, and it has to be scoped so one execution
   cannot read another's session.
2. **At-least-once for prompt steps.** When a reply is lost, is reissuing
   with session resume always safe, or does a strategy need a way to say
   "never reissue, mark failed"?
3. **Strategy schema growth.** What stops a strategy's parameters from
   growing into an expression language? The guard must be structural, in the
   schema, not a review rule.
4. **Runbook authoring surface.** Operators will not write YAML for a
   rotation procedure. The plan layer may need a generator or a template
   library for runbooks, and that is a different authoring story from CI.
5. **Migration order.** Extracting `reduce` from `advance`, turning
   `run_to_completion` into the command loop, adding the log beside the
   snapshot, then folding spin-check and scheduled mode in, is the order
   that keeps gates green at each step. Whether the log can be added before
   `workctl-resumable-workers` or is that feature is undecided.
6. **Where the converter lives.** R11's converter is `forgectl ci import`
   today. Whether it becomes a separate tool once compatibility stops being
   a language goal is open.

## See also

- [`statemachine-dsl-unification.md`](statemachine-dsl-unification.md) —
  the decision this document re-examines; its phases 1–3 and 5 are the code
  this document describes.
- [`../architecture-status.md`](../architecture-status.md) — the two proven
  gaps (transition owners, immutable binding) that R3 and R4 close.
- [`../code-reivew/20260917-134455-astra/04-workflow-engine-and-schema.md`](../code-reivew/20260917-134455-astra/04-workflow-engine-and-schema.md)
  — job/step CI semantics adopted by R10.
- [`daemon.md`](daemon.md) — the boundary R7 preserves.
- [`store-formats.md`](store-formats.md) — why the record in R4 is JSONL.
