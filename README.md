# ctl

`ctl` is a small set of elemental, Unix-like CLI tools for agent-driven software development: `forgectl`, `workctl`, and (coming soon) `contextctl`. Each does one job, reads and writes plain local files, and composes with the others through shared data formats rather than compiled dependencies. Each ships as a reference-implementation binary backed by an ordinary Rust crate, so it can be used as a library instead of shelled out to.

These tools are low-level and unopinionated about workflow — closer to `git` or `make` than to a platform. [Superfield](../)'s `sf` CLI is the opinionated layer built on top, wiring them together into one specific way of running agent-driven development.

## forgectl

**forgectl** is a local mini forge — a single Rust binary providing the coordination layer of a code-hosting platform (features, branches-as-PRs, CI gates, review verdicts, merge checks), with no web UI and no GitHub API: all state lives in a local database and local git. The one exception is `flowd`, a per-node daemon running under its own system uid that holds what must never sit inside the agent's uid — secret plaintext, the docker socket, the node's trunk-push credential — and performs privileged actions (confined step execution, `merge-feature`'s push, the gate audit log) on `forgectl`'s and `workctl`'s behalf; see `docs/technical/daemon.md` for the definitive spec of what it does and does not protect against. Features form a dependency DAG from which the tool derives what's ready to build, what can run in parallel, and when a branch is legal to merge. The merge queue is active: once a feature's required checklist work and tests are reported complete, its branch is current and conflict-free, and its recorded gates are green, forgectl merges it rather than waiting for a PR-style review phase. A human review is optional only when the feature's own checklist requires one. An auto loop (`forgectl tick`) drives that cycle end to end, making it a machine-readable scheduler for AI agents rather than a forge for humans clicking buttons.

forgectl can be driven two ways. Pair it with `workctl` below for an unattended agent loop, or skip workctl entirely and drive it from an interactive Claude Code, Codex, or OpenCode session via the shared [`plugins/forgectl`](plugins/forgectl) package — a plugin that makes forgectl the repo's task-planning source of truth, replacing GitHub-style project management, PR merges, and CI review with native agent skills that run `forgectl` directly.

See [`docs/architecture.md`](docs/architecture.md) for the full design.

## workctl

**workctl** is the headless-agent harness built on forgectl's data model — it drives inference by spawning headless agent CLIs (Claude Code, Codex, or another registered vendor) as subprocesses. It owns flows (scripted, repeatable procedures) and vendor/model routing and failover. Confinement is *shared* rather than owned: one isolation policy covers both the agent workctl spawns and the CI command forgectl runs, per `docs/technical/universal-isolation.md`. Where forgectl answers "what should be worked on next?", workctl answers "what prompt do I send the agent now, and what do I do with its response?"

It runs standalone as a flow/vendor runner, or paired with forgectl for unattended, end-to-end automation (`workctl work` / `workctl loop`). See [Usage modes](docs/architecture.md#usage-modes) for details.

## contextctl (coming soon)

**contextctl** will own context assembly — deciding what an agent actually sees for a given unit of work (files, docs, prior decisions, forge/workctl state) instead of leaving that to ad hoc prompt-stuffing. Not yet implemented.
## Hidden gh recovery aliases

`forgectl`'s documented interface is its normal help output and canonical
commands. It also recognizes a hidden, pinned set of `gh`-shaped command paths
as a recovery surface for agents trained on GitHub CLI. Those aliases do not
call GitHub or create pull requests: they preserve supplied arguments and show
the canonical forgectl command or documentation needed to accomplish the
intent. Run `forgectl --help` for supported commands.
