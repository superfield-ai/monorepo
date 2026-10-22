# ctl

`ctl` is a small set of elemental, Unix-like CLI tools for agent-driven work, including software development: `forgectl`, `workctl`, `flowd`, and `contextctl`. Each does one job and composes with the others through explicit files and service protocols. Each ships as a reference-implementation binary backed by an ordinary Rust crate, so it can be used as a library instead of shelled out to.

These tools are low-level and unopinionated about workflow — closer to `git` or `make` than to a platform. [Superfield](../)'s `sf` CLI is the opinionated layer built on top, wiring them together into one specific way of running agent-driven development.

## flowd

**flowd** is foundational: the per-node daemon that `forgectl` and `workctl` already build on, and that the proposed durable `contextctl` system will also require. It runs under its own system uid and holds what must never sit inside the agent's uid — secret plaintext, the docker socket, the node's trunk-push credential — then performs privileged actions on the clients' behalf. Its proposed contextctl role also includes durable management of multi-step context operations.

Two things route through flowd rather than existing inside `forgectl` or `workctl` themselves:

- **Container isolation.** The confined boundary that `docs/technical/universal-isolation.md` requires for every agent process and every CI step — image resolution, no ambient environment, no access to other files — is flowd's `SandboxConfig` and flowd's own `docker run`, under flowd's uid, never the caller's. Neither binary touches a docker socket directly.
- **The flow DSL's `run` steps.** `workctl`'s flow engine (`docs/technical/statemachine-dsl-unification.md`) is the one state machine both binaries schedule work through, and a step that runs a deterministic command — a CI step, a `run:` step — is dispatched to flowd for grant resolution, secret delivery, and execution rather than run in the caller's own process.

`forgectl`'s `gate` family (`set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import`) is checked against flowd's own policy the same way, so gate authority and the trunk-push credential live only in flowd, never in an environment variable a compromised agent process could set on itself. See `docs/technical/daemon.md` for the definitive spec of what flowd does and does not protect against, and `docs/technical/flowd.md` for the design rationale.

## forgectl

**forgectl** is a local mini forge — a single Rust binary providing the coordination layer of a code-hosting platform (features, branches-as-PRs, CI gates, review verdicts, merge checks), with no web UI and no GitHub API: all state lives in a local database and local git. Features form a dependency DAG from which the tool derives what's ready to build, what can run in parallel, and when a branch is legal to merge. The merge queue is active: once a feature's required checklist work and tests are reported complete, its branch is current and conflict-free, and its recorded gates are green, forgectl merges it rather than waiting for a PR-style review phase. A human review is optional only when the feature's own checklist requires one. An auto loop (`forgectl tick`) drives that cycle end to end, making it a machine-readable scheduler for AI agents rather than a forge for humans clicking buttons.

forgectl can be driven two ways. Pair it with `workctl` below for an unattended agent loop, or skip workctl entirely and drive it from an interactive Claude Code, Codex, or OpenCode session via the shared [`plugins/forgectl`](plugins/forgectl) package — a plugin that makes forgectl the repo's task-planning source of truth, replacing GitHub-style project management, PR merges, and CI review with native agent skills that run `forgectl` directly.

See the [product requirements](docs/prd.md) and [`docs/README.md`](docs/README.md) (the design documentation index,
assigning one canonical owner per design topic),
[`docs/architecture.md`](docs/architecture.md) for the full design and
[`docs/architecture-status.md`](docs/architecture-status.md) for the current
implementation evidence and remaining production gaps.

## workctl

**workctl** is the headless-agent harness built on forgectl's data model — it drives inference by spawning headless agent CLIs (Claude Code, Codex, or another registered vendor) as subprocesses. It owns flows (scripted, repeatable procedures) and vendor/model routing and failover, and runs both flow steps and forgectl's CI steps through flowd above. Where forgectl answers "what should be worked on next?", workctl answers "what prompt do I send the agent now, and what do I do with its response?"

It runs standalone as a flow/vendor runner, or paired with forgectl for unattended, end-to-end automation (`workctl work` / `workctl loop`). See [Usage modes](docs/architecture.md#usage-modes) for details.

## contextctl

**contextctl** currently provides a deterministic context assembler: callers select files and task text, and it produces a bounded bundle with a provenance manifest. Its proposed product scope adds durable context channels, session continuity, governed knowledge updates, and maintained compressed views at any scope or level of detail. In that design, contextctl and workctl are peers; contextctl depends on flowd for storage custody and multi-step context workflows. Workctl can prepare session context, submit logs for compaction, and let step agents read or propose updates. Storage, channels, semantic compression, the flowd context-workflow extension, and workctl integration are not yet implemented. See the [contextctl PRD](docs/technical/contextctl-requirements.md).

## Hidden gh recovery aliases

`forgectl`'s documented interface is its normal help output and canonical
commands. It also recognizes a hidden, pinned set of `gh`-shaped command paths
as a recovery surface for agents trained on GitHub CLI. Those aliases do not
call GitHub or create pull requests: they preserve supplied arguments and show
the canonical forgectl command or documentation needed to accomplish the
intent. Run `forgectl --help` for supported commands.
