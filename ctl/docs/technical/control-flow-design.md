# Control flow design: one reducer, thin drivers, flowd as authority

**Status: adopted 2026-11-10.** The owner settled the four
[Owner decisions](#owner-decisions) on 2026-11-10. This document is the design that
[`control-flow-problem-definition.md`](control-flow-problem-definition.md)
asks for. It keeps that document's requirements R1 to R12 and its solution
shape: one pure `reduce`, closed strategies, and an event log. It adds one use
case, records what the code does today, and gives an order of work.

This design removes more than it adds. It adds no crate, no step kind, and no
daemon.

## Summary

- **One engine.** `forge-flow-model` gains `reduce`, its events, and its
  commands. Every loop that advances a flow becomes a caller of it.
- **One driver loop.** `forge-flow` holds the only impure loop. It talks to
  the world through three ports: prompt, run, and log.
- **Hosts are thin.** workctl, forgectl CI, flowd's gate lane, and a product
  worker each supply ports. None of them owns an engine.
- **flowd is the authority.** It resolves grants, delivers secrets, spawns
  confined steps, and runs gates. It holds digest pins of flow files. It holds
  no copy of a step list.
- **Deletion comes first.** Three contradictions between the docs and the code
  are fixed before any new code is written.

## What the code does today

Each row was read in the code on 2026-11-10. "Docs say" quotes the document
that the code contradicts.

| # | Finding | Evidence | Docs say |
|---|---|---|---|
| F1 | One CI gate has four step sources. flowd v2 reads `gate_workflow` from its `policy.yaml`, or `pinned_policy.steps`, or an adopted policy. With no v2 listener, `run-ci` runs `.forgectl.yaml`'s `ci.command`. `run-ci` picks by whether a v2 listener is configured. | `crates/flowd/src/config.rs:506`, `crates/flowd-protocol/src/policy_pin.rs:36`, `crates/flowd/src/execution.rs:891-930`, `crates/core/src/config.rs:654`, `crates/workflow/src/lib.rs:711-717,1117-1170,1358-1362` | One definition per gate |
| F2 | Three loops advance a flow: `run_to_completion`, the `workctl work` loop, and the parallel batch loop, which `workctl run` also uses. Only the first checks the budget and the spin check, and only it records spend. | `crates/flow/src/executor.rs:288,354`, `workctl/src/feature_flow.rs:45,176,250`, `workctl/src/governance.rs:240,371,471`, `workctl/src/continuous.rs:461` | `architecture.md:986`: the hand-rolled loop is retired |
| F3 | An unconfined `run:` step runs on the host, in the caller's process, with no flowd. Observed with workctl 0.19.0 and no flowd running: exit 0 in 1 ms. | `crates/ci/src/exec.rs:12-26,1010-1014` | `technical/flowd.md:127`: never falls back to an in-process path. `architecture.md:1384`: never run unconfined |
| F4 | flowd schedules triggers, holds ordered step lists for gates and applications, and runs context operations. | `crates/flowd/src/triggers.rs:1-5`, `flowd-transports.md` 7.1.1, `crates/flowd-authority/src/context_ops/runtime.rs` | `technical/flowd.md:119`: no plan model, no DAG, no scheduling |
| F5 | Two traits and a struct are named `StepRunner`. Three traits are named `StepExecutor`. Their meanings are unrelated. | `crates/flow/src/executor.rs:263`, `crates/flowd/src/execution.rs:71`, `crates/flowd-authority/src/context_ops/executor.rs:392,601`, `crates/core/src/step.rs:96`, `melt/crates/melt-flow/src/runtime.rs:8` | — |
| F6 | workctl links flowd's server crate through `forge-ci`. forgectl links it through `forge-workflow` too. | `crates/ci/Cargo.toml:38`, `crates/workflow/Cargo.toml:25` | `technical/flowd.md:134`: workctl never links flowd's server side |
| F7 | Dead engine paths stay in the public API: `FlowExecutor`, `Scheduler`, `run_scheduled`, `run_jobs_sequential`, `JobRunner`, and `ci_exec_workflow`. | test-only callers. `crates/flow/src/jobs/mod.rs:150`, `crates/ci/src/workflow.rs:120` | `statemachine-dsl-unification.md`: `FlowExecutor` removal is open |
| F8 | The driver needs a whole `forge_core::Database`, and `forge-flow` depends on `forge-core` for parse and executor helpers too. A caller cannot run a flow file once against its own store. | `crates/flow/src/executor.rs:3,239,288-291`, `crates/flow/src/parse.rs:429-435,465,707`, `crates/flow/Cargo.toml:10` | R3: no dependency on persistence |
| F9 | `melt-flow` is a second graph engine with its own Rust format, a file journal, and no link to `melt-queue`, `melt-worker`, or `melt-inference`. No crate uses it but its example. | `melt/crates/melt-flow/src/graph.rs`, `journal.rs` | `melt/docs/plan.md:93` names a `docs/design/flow.md` that does not exist |
| F10 | No engine can express a step that submits outside work and resumes when it ends, hours later. | `melt/crates/melt-worker/src/worker.rs:471` has no parked outcome | Use-case table: "wait until condition" |

## A fourth use case: a product flow on a task queue

The problem definition has three use cases: the CI pipeline, the agent graph,
and the runbook. A product built on Melt adds a fourth. It runs a versioned
flow as a background task. One example is a flow that sends a document to a
model and stores the structured reply.

| Property | Product flow |
|---|---|
| Author | a developer or an agent. A person approves a version before it is live |
| Executor | the product's own queue worker, inside the product's container |
| Step duration | seconds, or hours when a step waits on a model batch |
| Steps | prompt and wait. No run step |
| Model access | an API client in the worker, never a vendor CLI |
| Authority | the container and its leased credentials. No flowd on the host |
| Resumable after crash | must resume, and must not pay for the same model call twice |
| Record | in the product's database, written through its queue API |

It adds four requirements. Each one is a narrowing of R3 to R5, not a new
mechanism.

- **A1. Linkable.** A product worker links the engine and the driver with no
  flowd, no `forge-core`, and no process spawn.
- **A2. Pending replies.** A port may answer "pending" with a handle. The
  engine records the handle. On resume the driver reissues the command under
  its original attempt key, and the port adopts the handle instead of
  starting new work.
- **A3. The prompt port is a trait.** A vendor CLI is one implementation. A
  model API client is another.
- **A4. The log store is a trait.** A file is one implementation. A product's
  database, reached through its queue API, is another.

## The design

### 1. The engine: `forge-flow-model`

`forge-flow-model` is already pure, and a boundary test holds its dependency
list. It gains what the problem definition specifies:

```rust
fn reduce(flow: &Flow, state: ExecState, event: Event) -> (ExecState, Vec<Command>);
```

- The events and commands are the ones the problem definition lists. This
  design adds one event, `StepPending { handle }` (A2).
- Step kinds stay as they are: `prompt`, `run`, and `wait`. There is no model
  kind. A model API call is a `prompt` step served by a different port.
- Strategies are closed Rust (R2). The first set is `once`, `retry`,
  `fan-out`, and `wait-until`. `race`, `pipeline`, and `supervise` follow as
  separate features.
- **Attempt key.** Every command carries an attempt key: execution id, step id, and attempt number. The log records it. Replay reissues under it (R5).
- **Strategy selection.** Assumption: a flow's strategy follows from its shape. `needs:` selects `fan-out`, a `wait` step selects `wait-until`, and a plain sequence is `once`. `retry` is set from Rust, not from the file, until a strategy key is designed under open question 3 of the problem definition.
- **Log format.** The log is `events.jsonl`, one event per line, entered in `store-formats.md` by the feature that adds it.
- Spend is one type, in this crate. Every command that can cost money carries
  the budget check. No host can skip it.
- Routing is a table lookup (R1). This design adds no use of the `${{ }}`
  expression grammar. Assumption: removing the grammar from existing flows is
  later work, tracked by open question 3 of the problem definition.

### 2. The driver: `forge-flow`

`forge-flow` keeps the one impure loop: pop a command, perform it, append the
event, reduce, persist. It talks to the world through three ports.

| Port | Performs | Implementations |
|---|---|---|
| `PromptPort` | a `prompt` step | vendor CLI (workctl), model API client (product) |
| `RunPort` | a `run` step | confined run through flowd (workctl, forgectl) |
| `LogStore` | append and replay of the event log (R4, R5) | `events.jsonl` (ctl), a product's database |

- The driver takes the three ports. It does not take a `forge_core::Database`
  (F8).
- A port returns `Finished`, `Refused`, `Failed`, or `Pending { handle, wake_after }`.
  `Refused` is a conclusion and is never retried (R8). `wake_after` is the
  port's hint for when to look again.
- **Reissue means adopt, never rerun.** On replay the driver reissues an
  in-flight command under its attempt key. The port adopts work it already
  started under that key. A port that cannot prove a step never started
  reports an unknown outcome. It never starts the step a second time. This is
  flowd's existing rule for gate steps (`flowd-transports.md`, "2026-09-14 Amendment: Atomic File-per-Object Checkpointing Store over SQLite").
- **Two entry points.** `run` drives a flow until it ends or waits. `step`
  performs one command and returns. A client-paced host, such as flowd's gate
  lane, and a host that runs several executions at once use `step`.
- Credentials, telemetry, and approval are not ports. Each host handles them
  inside its own port implementations.
- The colliding trait names (F5) are retired. `PromptPort` and `RunPort`
  replace `forge_flow::StepRunner` and `forge_core::step::StepExecutor`.
  flowd's own traits take names that say what they do.

### 3. Hosts

A host supplies ports and decides when to call the driver. It holds no
transition logic.

| Host | Ports | Replaces |
|---|---|---|
| workctl | vendor CLI, flowd run, file log | the three loops of F2. `flow run <file> --once` runs one file and exits |
| forgectl CI | flowd run, file log | `job_driver` and the `ci.workflow` walk, as the `fan-out` strategy (R10) |
| flowd gate lane | its own confined spawn, its durable store | the step sequencing inside `AttemptEngine` |
| product worker | model API client, the product's database through its queue API | `melt-flow`'s runner and `GraphIntent` |

The product worker host's `PromptPort` is the product's model client. It must
accept the attempt key as an idempotency key, so a crash does not pay for the
same model call twice.

The product worker host has no `RunPort`. A flow with a `run` step is refused
by name before any step starts. So a product never runs a shell, which a
distroless image does not have, and the question of an unconfined run never
reaches a product.

When a step is pending, the driver returns `Waiting` to the host. The product
worker host ends its queue task with a parked outcome, and the queue wakes it
at `wake_after`. A park does not use up the task's failure budget. The queue
counts parks apart from attempts, because the attempt count is also the
claim fence and must keep rising. The event log is the authority on the execution. The queue row is only
the wake-up.

### 4. flowd

flowd keeps its written role: grants, secrets, confined spawn, gates, and the
audit log. Three things change.

- **Pins, not copies.** A registered project's policy names its gate flow
  file by path and digest. flowd reads that file, refuses it when its digest
  is not the pinned one, and reads the steps with the shared parser. A
  candidate never supplies its own gate file. It records the file's path and
  digest in the manifest. A change to the gate file takes effect only when an
  operator pins the new digest (owner decision 2). `gate_workflow` step lists and the
  step lists of application registrations go away. The rule of zero
  caller-asserted scope is kept: a caller still sends only a pin (R7).
- **One CI gate source.** The flow file in the repository is the only list of
  a gate's steps (F1). `ci.workflow` in `.forgectl.yaml` becomes a reference
  to that file.
- **The contract is made true.** `technical/flowd.md` is corrected to say what
  flowd does: it owns CI triggers (owner ruling, 2026-10-19) and context
  operations (amendment, 2026-10-09). Neither moves in this design.

### 5. Unconfined run steps

The host-side fallback (F3) is removed. A `run` step with no container is
refused by name in workctl and forgectl, as `technical/flowd.md` already
says. The hidden `--debug-no-sandbox` flag keeps the old behaviour for a
person at a terminal. `workctl flow auto` and `flow run --once` gain the
flag. forgectl needs none, because its callers always pass an image. Unattended commands refuse the flag, as they do today.

### 6. Where the two crates live

`melt/docs/decisions.md` (2026-10-30) says no application binary links a ctl
implementation crate. ctl says the harness links no product. A1 needs a
product worker to link the engine and the driver.

The design moves `forge-flow-model` and `forge-flow` to the shared `crates/`
directory at the repository root, beside `fastenv`. Before the move,
`forge-flow` drops its last `forge-core` uses (F8). After it, CI package
selection and the product dependency allow list name the new paths, and
`melt-flow`'s test that bans `forge*` dependencies is changed. They become neutral
crates that ctl and Melt both link. If the owner refuses, the fallback is two
implementations of one format, held together by shared test vectors. That
fallback is what exists today, and it is the root of F9.

## Requirements check

| Requirement | How this design meets it |
|---|---|
| R1 no author-written control flow | Routing is a table. No new expression use |
| R2 closed strategies | Strategies are Rust in `forge-flow-model`. A new one is a plan feature |
| R3 one pure transition function | `reduce` in `forge-flow-model`. Every host calls it |
| R4 event-grained record | `LogStore` appends every event. State is a fold |
| R5 resume is replay | The driver replays the log and reissues under the original attempt key. A pending handle is adopted (A2) |
| R6 steering at the turn boundary | Unchanged from the problem definition: `Kill` plus a resumed `RunStep` |
| R7 authority sealed per step | A caller sends a pin. flowd resolves the step from the pinned file |
| R8 a refusal is a conclusion | `Refused` is a port result and is never retried |
| R9 operator steps are events | An operator step completes by `OperatorReported`. There is no approval node. `melt-flow`'s `HumanApproval` is not carried over |
| R10 CI is the degenerate case | `fan-out` over run steps. `job_driver` is retired |
| R11 Actions files are converted | Unchanged |
| R12 Rust only | Unchanged |
| A1 to A4 | Sections 1, 2, 3, and 6 |

## What is removed

- The `workctl work` loop and the parallel batch loop, as engines.
- `FlowExecutor`, `run_scheduled`, and `run_jobs_sequential`.
- The unconfined host-exec fallback in `forge-ci`.
- `gate_workflow` and application step lists in flowd's `policy.yaml`.
- `forge-ci`'s dependency on the `forge-flowd` server crate.
- `job_driver` and the `ci.workflow` walk, as engines.
- `melt-flow`'s `GraphIntent`, runner, file journal, `HumanApproval`, and its
  `flowd`, `runtime`, `lease_broker`, `fixture`, and `pb` modules. This
  supersedes Melt's decision of 2026-10-30 to carry flowd's protocol in
  `melt-flow`.

## Order of work

Steps 1 to 5 change no design. They make the code match the documents. Steps
6 to 9 build the engine. Steps 10 to 12 serve the fourth use case.

| # | Step | Depends on |
|---|---|---|
| 1 | Correct `technical/flowd.md`, `architecture.md:986`, and the dependency table at `architecture.md:990-1003` | — |
| 2 | Delete the dead engine paths (F7) and rename the colliding traits (F5) | — |
| 3 | Refuse an unconfined `run` step outside `--debug-no-sandbox` (F3) | — |
| 4 | Remove `forge-ci`'s and `forge-workflow`'s links to the `forge-flowd` server crate (F6) | — |
| 5 | flowd resolves gate steps from a pinned flow file. One CI gate source (F1) | — |
| 6 | Extract `reduce`, events, commands, attempt keys, and the event log into `forge-flow-model` | 2 |
| 7 | The driver takes three ports and no `Database`. Add `workctl flow run --once` | 6 |
| 8 | Put `workctl work`, `loop`, and the batch loop on the driver | 7 |
| 9 | Pending replies: `StepPending`, and adoption on replay (A2) | 7 |
| 10 | Cut `forge-flow`'s last `forge-core` uses, then move the two crates to the shared `crates/` directory | 7, 9, owner decision 1 |
| 11 | `melt-worker` gains a parked outcome | owner decision 4 |
| 12 | `melt-flow` becomes the product worker host | 9, 10, 11 |
| 13 | Put forgectl CI on the `fan-out` strategy, including `run-ci`'s own command walk | 5, 7 |
| 14 | Put flowd's gate lane on the driver through its `step` entry | 2, 5, 7 |

## Not in this design

- A model step kind, a nested-call step kind, or any new step kind.
- Flow versions, drafts, and approval inside the engine. They stay with each
  host.
- Moving CI triggers or context operations out of flowd.
- One confinement implementation for flowd, `forge-ci`, and the agent
  sandbox. It is worth doing and is its own design.
- A status endpoint on flowd, cross-node execution, and approval gates on
  automated work. They stay non-goals.

## Owner decisions

Settled by the owner on 2026-11-10.

| # | Decision | Answer | Basis |
|---|---|---|---|
| 1 | `forge-flow-model` and `forge-flow` move to the shared `crates/` directory, and Melt may link them | Yes | `docs/engineering-strategy.md` lets Melt link listed Superfield libraries and bars only the harness binaries from products. Out of `ctl/`, the two crates are libraries, not harness. |
| 2 | Where a gate's steps come from, and how a change to them takes effect | The flow file pinned by path and digest in flowd's policy. A change takes effect when an operator pins the new digest | Owner answer, 2026-11-10. It replaces an earlier answer of the same day (trunk's file, no operator re-pin). A pinned digest keeps the rule of `policy-pinned-manifest` that a change cannot erase its own gate. |
| 3 | An unconfined `run` step is refused outside `--debug-no-sandbox` | Yes | `universal-isolation.md`, `flowd.md`, and `architecture.md` already say a run step is never unconfined. |
| 4 | `melt-worker` gains a parked outcome | Yes | Melt puts slow work on the queue and runs sparse workers. A worker blocked for hours breaks both. The change is additive. |

## Open questions

1. Crash between a port's effect and the log append. The driver reissues
   under the same attempt key, so each port must honour that key. Which ports
   can, and what does a port that cannot do?
2. Running executions at the cut-over. Does a `flow_executions` row migrate
   to an event log, or does it finish on the old loop?
3. Runbooks. A Melt runbook is a workctl flow today, and its promotion is
   checked twice. Does the `OperatorReported` event remove the second check?
4. CI requeues an in-flight job as a new attempt (`crates/flow-model/src/job_sched.rs:23-26`).
   R5 reissues under the old key. Assumption: CI keeps its requeue rule,
   because a CI job is safe to rerun from the top (use-case table).
5. A project gated by flowd v2 loses `ci.command` as a step source. Is any
   project still relying on it?
6. The six open questions of the problem definition still stand.

## See also

- [`control-flow-problem-definition.md`](control-flow-problem-definition.md):
  the requirements this design answers.
- [`statemachine-dsl-unification.md`](statemachine-dsl-unification.md): the
  adopted decision that both documents build on.
- [`flowd.md`](flowd.md) and [`daemon.md`](daemon.md): flowd's contract.
- `melt/docs/architecture.md`, the `melt-flow` row.
