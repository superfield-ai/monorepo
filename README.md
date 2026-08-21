# ctl

`ctl` is a small set of elemental, Unix-like CLI tools for agent-driven software development: `forgectl`, `workctl`, and (coming soon) `contextctl`. Each one does one job — planning/merge-queue state, agent execution, and context assembly, respectively — reads and writes plain local files, and composes with the others through shared data formats and subprocess calls rather than compiled dependencies. Each ships as a reference-implementation CLI binary, but the logic behind it lives in an ordinary Rust crate (`forge-core`, `forge-flow`, `forge-agent`, …), so any of them can be pulled in as a library and driven directly instead of shelled out to.

These tools are deliberately low-level and unopinionated about workflow — closer to `git` or `make` than to a platform. [Superfield](../)'s `sf` CLI is the opinionated layer built on top: it wires `forgectl`, `workctl`, and `contextctl` together into one specific way of running agent-driven development, the way a build system might wire together compilers and linkers. Using `ctl`'s tools directly means keeping that wiring yourself, in exchange for not being locked into Superfield's choices.

## forgectl

**forgectl** (binary alias: `fctl`) is a local mini forge — a single Rust binary providing the coordination layer of a code-hosting platform (features, branches-as-PRs, CI gates, review verdicts, merge checks) with no server, no web UI, and no GitHub API: all state lives in a local database and local git. Features and groups (a recursive grouping type — what used to be the fixed "phase"/"release" levels are just two conventional depths of it now) form a dependency DAG from which the tool derives what is ready to build, what can proceed in parallel, and when a branch is legal to merge. An auto loop (`fctl tick`) drives that cycle end to end, making it a machine-readable scheduler for AI agents rather than a forge for humans clicking buttons.

See [`architecture.md`](architecture.md) for the full design, including the [DAG-as-merge-queue](architecture.md#the-dag-is-a-merge-queue-extended-backwards) model and [`claude-plugin/forgectl`](claude-plugin/forgectl), a private Claude Code plugin for using forgectl as a repo's task-planning source of truth from inside a Claude Code session.

## workctl

**workctl** is the headless-agent harness built on top of forgectl's data model — it drives inference by spawning headless agent CLIs (Claude Code, Codex, or another registered vendor) as subprocesses. It owns flows (scripted, repeatable procedures — a Claude Code "skill" ported into workctl is just a registered flow), vendor/model routing and failover, and sandboxing (containers, not just a worktree). Where forgectl answers "what should be worked on next?", workctl answers "what prompt do I send the agent now, and what do I do with its response?".

workctl is deliberately **inference-agnostic from forgectl's side of the boundary but not the reverse**: forgectl knows nothing about agents or models, while workctl links `forge-core` for the shared DB format and optionally shells out to a `--forge`-named binary (default `forgectl`) for worktree, sync, and merge operations — never a compiled dependency on the `forgectl` crate itself. It runs standalone (just a flow/vendor runner, no forge involved), or paired with forgectl for fully unattended, end-to-end automation (`workctl work` / `workctl loop`). See [Usage modes](architecture.md#usage-modes) in the architecture doc for the three ways to adopt it.

## contextctl (coming soon)

**contextctl** will own context assembly — deciding what an agent actually sees for a given unit of work (which files, docs, prior decisions, and forge/workctl state get loaded into a prompt) instead of leaving that to ad hoc prompt-stuffing. Not yet implemented.

## Why separate tools

Each tool is useful alone and has a narrow job: forgectl is the plan and merge-queue state, workctl is the execution harness, contextctl will be context assembly. None compiles against the others — they share data through plain files (`.forgectl.db`) and, where needed, call each other's CLI as a subprocess. That means any one of them can be swapped for a different implementation that speaks the same file format or subcommands, and any one of them can be adopted without pulling in the rest.
