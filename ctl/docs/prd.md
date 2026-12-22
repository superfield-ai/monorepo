# ctl product requirements

**Status:** proposal, 2026-10-22. This document owns the product scope of ctl
as a whole: who it is for, what problem it solves, what it must do, and what it
must never do. It states requirements, not design. The design is in
[`architecture.md`](architecture.md), the order of work is in
[`engineering-plan.md`](engineering-plan.md), and live status is
`forgectl show-plan`. Where this page and the plan disagree about status, the
plan wins.

## 1. Product definition

ctl is a small set of elemental, Unix-like CLI tools for agent-driven work,
including software development. The tools are `forgectl`, `workctl`, `flowd`
and `contextctl`. Each does one job. Each composes with the others through
explicit files and service protocols. Each ships as a reference binary backed
by an ordinary Rust crate, so a caller can link it as a library instead of
shelling out.

ctl is low-level and unopinionated about workflow, closer to `git` or `make`
than to a platform. Superfield's `sf` CLI is the opinionated layer built on top.

### Goal

An operator installs flowd on one Linux node, points `workctl run` at a
repository with specced features in a forgectl plan, and walks away. They come
back to a trunk with those features merged in dependency order. Every merge is
backed by a green containerised gate that flowd ran and recorded. A feature the
loop cannot finish is parked with a named reason, never held for approval.
Nothing an agent process can set, read or send over a socket gives it the power
to merge, push or reach a secret.

### Thesis

Agents that drive development through ctl spend less effort on project
management and git than the same agents driving it through a hosted forge.
Measuring this is a requirement of the product (see section 7).

## 2. Users

| User | Needs from ctl |
|---|---|
| **Operator** | Install once, start unattended work, read a trustworthy record of what merged and why anything stopped. |
| **Agent** | A machine-readable answer to "what do I work on next", a bounded set of commands, and context that survives its own session. |
| **Consumer repository** | Use flowd as its CI gate and forgectl as its plan, with no root and no ctl-specific layout. |
| **Integrator** | Link a crate or speak a protocol instead of scraping CLI output. |

## 3. Product-wide requirements

### P1. No human in the loop

The loop never waits for approval. The gate is the approval. Work that cannot
finish is parked with a named reason for the operator to fix at the spec.
There are no pull requests and no code-review gate.

### P2. Authority outside the agent

Merge, trunk push and secret access are held by flowd, under its own uid, and
checked against its own policy. No environment variable, file or socket
message that an agent process controls grants them. Where an install profile
cannot hold this (a same-user install), the product says so and treats the
recorded result as developer evidence only.

### P3. Confinement by default

Every agent process and every CI step runs in a container with no ambient
environment, only the network, images, crates and secrets it was granted, and
no access to other files. If confinement cannot be set up the run is refused
by name. It is never run unconfined as a fallback.

### P4. Refusals are named

Every refusal says what refused, why, and the command to run instead.

### P5. No root, no assumed layout

flowd, forgectl, workctl and the installer run as an ordinary user and assume
no system layout.

### P6. Honest gates

A green verdict means what it says. A skipped test is named with its reason.
A merge verdict must contain current trunk. A test that passes with its guard
deleted does not count as covering the guard.

### P7. The plan is data in git

The plan is a git repository of readable files. Its history is its backup. A
plan written by a newer binary loads and upgrades forward. A plan can move
between machines.

### P8. Composable tools

Each tool is usable alone. forgectl runs without workctl, from an interactive
Claude Code, Codex or OpenCode session. workctl runs as a plain flow and
vendor runner without forgectl. A boundary between tools is code, not
convention: forgectl does not know an LLM exists.

## 4. Per-tool requirements

### 4.1 forgectl: the local forge

forgectl is the coordination layer of a code-hosting platform with no web UI
and no GitHub API.

- **F1.** Track features, groups and their dependency DAG, and derive from it
  what is ready, what can run in parallel, and when a branch may merge.
- **F2.** Record claims with a lease so two workers never hold one feature,
  and release them on merge.
- **F3.** Record CI facts per commit and derive the review verdict from them.
- **F4.** Run an active merge queue: merge once required checklist work is
  reported complete, the branch is current and conflict-free, and recorded
  gates are green.
- **F5.** Offer an auto loop (`forgectl tick`) that is a machine-readable
  scheduler for agents.
- **F6.** Report releases due when a plan group completes, and refuse the next
  feature until the release is cut.

### 4.2 workctl: the headless agent harness

workctl owns flows and vendor routing. It answers "what prompt do I send the
agent now, and what do I do with its response".

- **W1.** Drive headless agent CLIs (Claude Code, Codex, other registered
  vendors) as subprocesses, with model routing and failover.
- **W2.** Own flows: scripted, repeatable procedures in one state-machine DSL
  shared with CI workflows.
- **W3.** Run unattended against a forgectl plan (`workctl work`, `loop`,
  `run`), with the agent sandboxed. An unattended run refuses `--debug-no-sandbox`.
- **W4.** Never select, claim, set verdicts or merge from inside an agent
  step. Those stay with forgectl.
- **W5.** Cancel a unit that exceeds its outer timeout before touching its
  claim, so a unit never races its own retry.

### 4.3 flowd: the per-node daemon

flowd is foundational. It holds what must never sit in the agent's uid and
acts on the clients' behalf.

- **D1.** Hold secret plaintext, the docker socket and the trunk-push
  credential.
- **D2.** Run every confined agent step and CI step in its own container.
- **D3.** Check the gate family (`set-ci`, `merge-feature` and the others)
  against its policy.
- **D4.** Run any consumer repository's CI as an ordinary user, with the
  granted egress, images and crates, and release every slot, holder file,
  container and network when a run ends.
- **D5.** Stay current: a client refuses to use a daemon older than itself.
- **D6.** Host bounded context operations for contextctl (see 4.4).

### 4.4 contextctl: durable, governed context

The full requirements are in
[`technical/contextctl-requirements.md`](technical/contextctl-requirements.md).
In summary:

- **C1.** Work that outlives one agent session continues from durable context.
  A later session picks up where an earlier one stopped.
- **C2.** Nothing stale or unauthorised leaks into a session.
- **C3.** Corrections are accepted only through authorised proposals.
- **C4.** Context is assembled deterministically, bounded, with a provenance
  manifest. This part is implemented today.
- **C5.** contextctl is a peer of workctl and depends on flowd for storage
  custody and multi-step operations.

## 5. Out of scope

- A web UI, a hosted forge, or GitHub integration.
  *Amended 22 December 2026* (Owner decision, 22 December 2026, recorded in
  [docs/prototypes/forge-prototype-plan.md](../../docs/prototypes/forge-prototype-plan.md)
  section 3). Platform owns the hosted forge and its pages. ctl still builds
  neither. Agents act there and humans read. Platform is ctl's customer, so
  ctl evolves to serve it. The engineering choice that follows is not the
  owner's words: ctl owns one program, `forgectl-hosted-plan`, that serves one
  project's plan to Platform over loopback HTTP
  ([architecture.md](architecture.md#the-hosted-plan-adapter)).
- Pull requests, human review gates, or "waiting on human" states.
- Choosing the workflow. That is `sf`.
- Teaching forgectl about prompts, vendors or models.
- Parsing CI output for structure. Exit code 0 is green.
- Running unconfined as a convenience.

## 6. Delivery order

The order is fixed by operator ruling on 2026-10-19 and detailed in
[`engineering-plan.md`](engineering-plan.md):

1. A useful flowd for every consumer. Covers P2, P3, P5, D1 to D5.
2. Autonomous workctl and forgectl. Covers P1, P6, F1 to F6, W1 to W5.
3. contextctl fully functional. Covers C1 to C5.
4. Monorepo agent sessions dogfooding the tools.

## 7. Success measures

| Measure | Evidence |
|---|---|
| The goal holds | One recorded `workctl run`, agent sandboxed, merges a feature of this repository with no human input. |
| flowd serves consumers | On a clean node, as a user with no root, the monorepo's `forgectl run-ci` goes green with no hand-primed cache. |
| Continuation works | The continuation qualification test passes in CI, and the company and support profiles meet their preregistered margins. |
| Dogfooding | For one week of monorepo work, every merge goes through `forgectl merge-feature` on a green flowd run. |
| The thesis | The matched-corpus evaluation (`crates/eval`) run on a real harness, model and workload, with the report recorded. |
| Guards bite | Every "Prevented" claim in [`technical/daemon.md`](technical/daemon.md#2-boundary-claims-stated-precisely) has a test that goes red when its guard is deleted. |

## 8. Open questions

- The thesis measurement has no owner or budget. The harness exists. A real
  run has not been done, and the release decision is on `hold`.
- The `legacy_uid` listener on this node cannot push, so release tags are cut
  by hand (`ctl-flowd-legacy-uid-no-push`).
