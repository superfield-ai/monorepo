# Architecture

## Plan Repo

This repository uses a single source-of-truth database `.forgectl.db` (bincode format, `SCHEMA_VERSION = 1`) that records the full plan: features, groups, dependencies, claims, and CI/test results. Every mutating command loads the database, mutates it, and atomically saves it (temp file, fsync, rename) — so the on-disk state is always consistent even across concurrent writes or crashes.

## Per-File Format Versions

The database file begins with the magic `FORGEDB\0` little-endian `u32` schema version followed by the bincode payload. `SCHEMA_VERSION` in `crates/core/src/db.rs` is a monotonic integer — increment it on every change to a persisted type (new field, changed type, renamed variant). Bincode is positional and not self-describing, so a build reading a mismatched file refuses to load: same version loads, newer version refuses with "Upgrade forgectl", older version refuses with "no migration exists yet", and no magic refuses with "layout unknown, would decode as garbage".

## Write Lock

Every save rewrites the whole file, so a process that loaded a database, worked for a while, and then saved would silently discard anything another process wrote in between — and `workctl loop` holds one open for minutes. `load` records the file's `(mtime, length)`; `save` refuses if that has changed, naming the reason. Readers are not blocked and no lock is held: the check turns a silent lost update into an error, which is what the "not meant to run concurrently" note previously left to good behaviour. A database that was never loaded, and a process saving repeatedly over its own writes, are both unaffected.

The forge CLI lives in a **library** (`src/lib.rs`, exposing `run()`) with one thin binary over it: `forgectl` (`src/main.rs`). It used to ship a second, `fctl` (`src/bin/fctl.rs`), as a short alias; retired once every self-description the tool emits — the version banner, clap's usage output, every capability refusal — turned out to already say `forgectl`, so the alias was teaching agents a name the binary did not actually answer to.

## Two Binaries, Two Jobs

- `target/debug/forgectl` — the build **under test**. Changes go here. Rebuilt by every `cargo build`.
- `target/release/forgectl` — the build **you dogfood with**. Drives the plan. Rebuilt only when you decide the tree is good enough.

Binary resolution order: `$FORGECTL_BIN`, then `<repo-root>/target/release/forgectl`, then `forgectl` on `PATH`. Never `target/debug`.

## The DAG is a merge queue, extended backwards

The closest existing thing to what `forgectl` does is a **merge queue** — GitHub's, or bors/Zuul/Graphite before it. A merge queue exists because two pull requests can each be green in isolation and broken once both land, so it refuses to trust a green check taken against a stale base: it serializes candidate merges, re-tests each against the trunk it will actually land on, admits them in order, and evicts the ones that fail.

`forgectl` runs that same loop, and the pieces line up almost one to one:

| Merge queue | forgectl | Where |
|---|---|---|
| Queue of candidates | Ready features, in plan order | `dag::ready_features`, `dag::select_next` |
| Admission gate ("is this landable?") | `check-merge-ready` reason codes | [Merge readiness checks](#merge-readiness-checks) |
| Land the head of the queue | `merge-feature` | trunk from `show-default-branch` |
| "Tested against a stale base" | `branch-behind` reason code | rebase before the gate passes |
| Batching entries whose *declared* files don't overlap (speculative slots only) | `parallel_safe`, parallel groups, `expected_touchpoints` | `dag::select_batch` |
| Priority insertion / queue jump | `bump-now` | overrides plan order, never dependencies |
| Evicting an entry that keeps failing | Spin detection | `dag::is_spinning`, `SPIN_THRESHOLD` |

Two differences are the point of the thing rather than incidental.

**It is ordered by declared dependencies, not arrival order.** A merge queue is FIFO over whoever finished first, which makes the order an accident of timing. forgectl's order comes from the dependency DAG plus group plan order, so it is the same on every machine and every run, and it is knowable before any of the work starts. That is what makes it answerable without an LLM call: "what is next" is a graph query, not a judgement.

**It extends the queue backwards past the code.** A merge queue only ever orders *finished* work waiting to land. The same ordering machinery here runs from before the work exists — `select-next` hands out what to *build*, and `check-merge-ready` gates what may *land*, off one graph. `forgectl capture` is the on-ramp for work that got started without a queue entry at all; the [trunk guard](#trunk-hygiene) is the refusal to hand out a new entry while the last one is still loose in the working tree.

**It is active, not a PR-review queue.** There is no draft-to-ready-for-review handoff and no default human approval pause. An agent is responsible for completing the feature's required checklist items and test criteria, recording the evidence, and refreshing the branch facts. `forgectl` is deliberately agnostic about how those obligations were satisfied: a checklist may require human review, but that is a feature requirement rather than a universal platform gate. Once the current, conflict-free branch has the required recorded CI and derived review facts, `check-merge-ready` is green and the queue merges it immediately. A claim, an agent's assertion, or a partially checked checklist never substitutes for those recorded merge facts.

## Usage modes

The two binaries are loosely coupled, Unix-tool style: each is useful alone, and the only thing binding them at runtime is a shared file format (`.forgectl.db`) plus a handful of optional subprocess calls, not a compiled dependency in either direction (see [Dependency direction](#workspace) and [Coupling, precisely](#coupling-precisely) below). They can be adopted at three independent levels: **forgectl alone**, **workctl alone**, or **forgectl plus workctl**. Which one fits depends on whether an existing agent harness (Claude Code, say) is already your home base, whether you just need a flow/vendor runner with your own notion of "what's next," or whether you want an unattended loop that owns the whole cycle.

### forgectl standalone — home base is an existing harness

If Claude Code (or another agent harness) is already how work gets organized, forgectl can be adopted purely as its plan/state layer, with no workctl involved at all. Three ways this shows up:

- **a) Custom skills that shell out to `forgectl`.** A Claude Code skill's actions are just shell commands, so a skill can call `forgectl show-ready`, `forgectl select-next`, `forgectl set-status`, and so on to read and mutate the DAG as part of an ordinary session.
- **b) A Claude Code plugin that designates forgectl as the way to organize work.** Instead of one bespoke skill, a plugin can register forgectl-aware commands project-wide, so any session in a repo with the plugin installed treats `.forgectl.db` as the source of truth for what to build next.
- **c) Adhoc REPL work against `forgectl shell`.** A human, or an agent in an interactive session, can use the interactive shell mode to sort, reorder, annotate, and add to forge state by hand, while a separate autonomous loop — `workctl loop`, or something else entirely — drives the actual feature work elsewhere against the same DB.

### workctl standalone — a flow/vendor harness with no forge involved

workctl can run with no `forgectl` binary on the machine at all. At the Cargo level `workctl` links `forge-core`, `forge-flow`, `forge-supervisor`, `forge-agent`, and — since `run:` steps landed — `forge-ci`, for the one type `forge_ci::exec::RunExecutor` and nothing else (see [Dependency direction](#workspace)) — never the `forgectl` crate — and confines its DB use to the `vendors`, `flows`, and `flow_executions` tables. A missing `--db` file just loads as an empty `Database`, so there's nothing to run first to bootstrap one.

What this gets you without forgectl:
- **Flow and vendor management is untouched.** `workctl flow register/list/show/versions/approve/rollback`, `workctl flow start/advance/auto`, `workctl vendor add/list`, and `workctl sandbox` never reference the forge — they only read/write the tables above.
- **`workctl work --feature <id>`** (an explicit `--feature`, and none of `--sync`/`--worktree`/`--merge`) skips `Database::select_next()` and every forge shell-out — it just needs *some* feature record already sitting in the shared DB. Nothing requires that record to have been put there by `forgectl`; anything that writes a valid `forge_core::Database` file works.

What you give up by staying standalone: DAG-based work selection (`select_next()`, used when `--feature` is omitted), worktree isolation (`--worktree`), and git/CI-derived readiness (`--sync`, and merge gating via `--merge`) — all three are forge features, described under [forgectl standalone](#forgectl-standalone--home-base-is-an-existing-harness) above and in [Coupling, precisely](#coupling-precisely) below. Own that yourself, or reach for the next mode.

### workctl + forgectl together — a headless supervisor closing the whole loop

If the goal is unattended, end-to-end automation — a loop that selects work, drives an agent, and verifies the result with no human in it, rather than "Claude Code with forge state on the side" — that's workctl pointed at a real forge. `workctl work`/`workctl loop` (below) delegate the actual coding to a headless agent CLI, which can be Claude Code itself (via the `claude` vendor preset) or another registered vendor, and delegate work selection, worktrees, and readiness back to `forgectl`.

> **Not yet dogfoodable here.** workctl is not yet in use on this repo. Until `workctl-continuous-loop` and `workctl-resumable-workers` land and pass dogfooding, the unattended loop is the interim stopgap described in the note on the "Why workctl on top of forgectl?" section: the vendor plugin surfaces (claude/codex/opencode entries, each a bounded turn re-invoked by an OS scheduler) driving forgectl primitives only. That is interim scaffolding tracked as `plugin-loop-stopgap` in the plan, retired when workctl passes dogfooding; nothing in it is load-bearing for workctl.

## Coupling, precisely

The earlier table still holds: standalone forgectl treats the forge as a library/CLI that any harness — including a human typing into a shell — can call into, and standalone workctl treats the flow/vendor layer as usable with no notion of a forge at all. Put together, the coupling between them is intentionally thin and comes in two distinct forms, neither of which is a compiled dependency:

- **Library-level**: both binaries link `forge-core` for the DB format, and both now link `forge-ci`. The harness links it for exactly one type — `RunExecutor`, which runs a `run:` step's commands (`grep -rn forge_ci workctl/src` is one line) — because the step engine is shared and reimplementing `run:` in the harness would be a second opinion about which kinds exist. Two consequences worth stating plainly: `workctl` reaches `forge-git` transitively through it, since spawning a command *is* `forge_git::run_in("sh", …)`; and it still names no `forge-git`, no `forge-workflow` and no `forgectl` dependency of its own, so it derives no readiness and no verdict. It's coupled to the shared, inference-agnostic data model plus that one deterministic executor — not to the forge binary, and not to anything that decides what is true.
- **Process-level, and entirely opt-in**: `workctl work`/`loop` shell out to a binary named by `--forge` (default `"forgectl"`) for exactly three things — `ensure-worktree`/`find-worktree`/`cleanup-worktrees` behind `--worktree`, `sync-all` behind `--sync`, and `merge-feature` behind `--merge` — plus `select_next()` reading forge-populated `features`/`groups` when `--feature` is omitted. None of these run unless asked for; swapping `--forge` to point at anything that implements the same handful of subcommands works exactly as well, which is the point of shelling out instead of linking.

## Data flow between the binaries

(Data flow diagram omitted for brevity)

## Concurrent writers

Every save rewrites the whole file, so a process that loaded a database, worked for a while, and then saved would silently discard anything another process wrote in between — and `workctl loop` holds one open for minutes.

`load` records the file's (mtime, length); `save` refuses if that has changed, naming the reason. Readers are not blocked and no lock is held: the check turns a silent lost update into an error, which is what the "not meant to run concurrently" note previously left to good behaviour. A database that was never loaded, and a process saving repeatedly over its own writes, are both unaffected.

## Persistence

- **Format**: Bincode (binary, not human-readable), pinned to `=1.3.3`.
- **File**: Single file, default `.forgectl.db`, configurable via `--db <path>`.
- **Write strategy**: Every mutating command saves immediately after execution.
- **Atomicity**: Writes go to a temp file (`<db>.tmp`), then `fsync`, then `rename` over the target. A crash mid-write leaves the old file intact.
- **Read-only commands**: Do not touch the database file.
- **Startup**: If the DB file exists, it is loaded. If it doesn't, a fresh empty database is created. A missing file is not an error.

## Schema versioning

Every saved file begins with the magic `FORGEDB\0` and a little-endian `u32` schema version, followed by the bincode payload.

`SCHEMA_VERSION` in `crates/core/src/db.rs` is a **monotonic integer — increment it on every change to a persisted type**: a new field, a changed type, a renamed variant. Bincode is positional and not self-describing, so a build reading a mismatched file does not fail cleanly on its own; this integer is what makes it fail cleanly.

| File | Result |
|---|---|
| Same version | Loads |
| Newer version | Refused: "Upgrade forgectl" |
| Older version | Refused: no migration exists yet |
| No magic (pre-versioning) | Refused: layout unknown, would decode as garbage |

Migrations are not implemented at the bincode layer. When one is needed there, dispatch on the version in `check_header` rather than refusing.

**A load failure is fatal, by design.** A *missing* file already loads as an empty database, so an error always means the file exists and cannot be read. Both binaries exit non-zero rather than continuing — otherwise the next mutating command would save an empty database straight over the user's real one.

## Motivation

**Why forgectl instead of `gh`?** Coordinating work through `gh` — issues, PRs, labels, status checks — means every read and write goes through GitHub's API, and in an agent loop it often means an LLM call just to answer something mechanical: is this ready to merge, what's next in the queue. That's slow, and it spends inference on questions that have a deterministic answer. What agent-driven development actually needs from a forge, at this point, is narrower than what `gh` provides: **worker lanes** (what can run in parallel right now), **a ledger** of what's planned and what's done, and **CI gates**. All three are computable locally and deterministically from git and a small dependency DAG — no server round trip, no model call to find out what's ready. forgectl is that minimum coordination layer, running against a local file instead of a hosted API.

### The DAG is a merge queue, extended backwards

The closest existing thing to what `forgectl` does is a **merge queue** — GitHub's, or bors/Zuul/Graphite before it. A merge queue exists because two pull requests can each be green in isolation and broken once both land, so it refuses to trust a green check taken against a stale base: it serializes candidate merges, re-tests each against the trunk it will actually land on, admits them in order, and evicts the ones that fail.

`forgectl` runs that same loop, and the pieces line up almost one to one:

| Merge queue | forgectl | Where |
|---|---|---|
| Queue of candidates | Ready features, in plan order | `dag::ready_features`, `dag::select_next` |
| Admission gate ("is this landable?") | `check-merge-ready` reason codes | [Merge readiness checks](#merge-readiness-checks) |
| Land the head of the queue | `merge-feature` | trunk from `show-default-branch` |
| "Tested against a stale base" | `branch-behind` reason code | rebase before the gate passes |
| Batching entries whose *declared* files don't overlap (speculative slots only) | `parallel_safe`, parallel groups, `expected_touchpoints` | `dag::select_batch` |
| Priority insertion / queue jump | `bump-now` | overrides plan order, never dependencies |
| Evicting an entry that keeps failing | Spin detection | `dag::is_spinning`, `SPIN_THRESHOLD` |

Two differences are the point of the thing rather than incidental.

**It is ordered by declared dependencies, not arrival order.** A merge queue is FIFO over whoever finished first, which makes the order an accident of timing. forgectl's order comes from the dependency DAG plus group plan order, so it is the same on every machine and every run, and it is knowable before any of the work starts. That is what makes it answerable without an LLM call: "what is next" is a graph query, not a judgement.

**It extends the queue backwards past the code.** A merge queue only ever orders *finished* work waiting to land. The same ordering machinery here runs from before the work exists — `select-next` hands out what to *build*, and `check-merge-ready` gates what may *land*, off one graph. `forgectl capture` is the on-ramp for work that got started without a queue entry at all; the [trunk guard](#trunk-hygiene) is the refusal to hand out a new entry while the last one is still loose in the working tree.

**It is active, not a PR-review queue.** There is no draft-to-ready-for-review handoff and no default human approval pause. An agent is responsible for completing the feature's required checklist items and test criteria, recording the evidence, and refreshing the branch facts. `forgectl` is deliberately agnostic about how those obligations were satisfied: a checklist may require human review, but that is a feature requirement rather than a universal platform gate. Once the current, conflict-free branch has the required recorded CI and derived review facts, `check-merge-ready` is green and the queue merges it immediately. A claim, an agent's assertion, or a partially checked checklist never substitutes for those recorded merge facts.

The practical consequence is that "worker lanes" and "merge queue" stop being two systems. A conventional setup needs a planner to decide what to work on and a merge queue to decide what may land, and the two share no state, so nothing prevents four agents being handed four features that all edit the same file. Here both answers are derived from one DAG, and `select_batch` fills a **speculative** slot only from features whose `expected_touchpoints` miss every pick already in the wave — so the parallelism it *volunteers* is parallelism the queue can absorb. Three limits, all real, none of them small enough to leave out:

- **The head of the wave is not gated at all.** Plan order owns the primary pick, and `bump-now` can make that head several features at once; `select_batch_with_skips` builds it before the touchpoint loop runs, so two `bump-now` features that both declare `src/lib.rs` are still handed out together, with no `SKIP` line. Verified against the built binary, not inferred.
- **The check compares two *declarations*, not two diffs.** A file neither feature listed in `expected_touchpoints` is a collision no selector can see, so a thin declaration buys a thin guarantee.
- **The audit does not backstop every blind record.** `audit-features` reports `missing expected_touchpoints` (and `parallel_safe=true with empty expected_touchpoints`) from `specced` onward, but `dag::touchpoint_findings` returns early on a `proposed` record and says only `missing acceptance_criteria` about it — which is exactly the shape a bare `add-feature` leaves behind. `validate-feature` and `show-feature` are quiet about it too — all three checked against the built binary — so for those records the scheduler's own `SKIP` line is where the emptiness surfaces.

Where the scheduler can act on blindness it refuses rather than assumes: a candidate declaring nothing loses the speculative slot, though a blind feature can still be the primary, since plan order owns that pick (see [How the waterfall works](#how-the-waterfall-works)).

**Why workctl on top of forgectl?** forgectl deliberately doesn't know an LLM exists. Everything that follows from actually running an agent against the plan it derives needs its own layer: **scripted skills**, so a procedure runs the same way every time instead of the agent improvising it — this is what makes evaluation less stochastic; **isolation stronger than a worktree**, since a worktree scopes where an agent *starts*, not what it can touch (see [Sandboxing](#sandboxing) below) — containers are the actual boundary; **multi-model routing and failover**, since one hardcoded vendor means one bad model or one outage stalls the whole loop; and **integration with the local, offline forge** itself, rather than re-deriving readiness and dependency logic inside the harness. workctl is that layer.

> **Not yet dogfoodable here.** workctl is not yet in use on this repo. Until `workctl-continuous-loop` and `workctl-resumable-workers` land and pass dogfooding, the continuous loop is driven by the vendor plugin surfaces — the claude/codex/opencode entries re-invoked by an OS scheduler — against forgectl primitives only. That is interim scaffolding tracked as `plugin-loop-stopgap` in the plan, retired when workctl passes dogfooding; nothing in it is load-bearing for workctl.

## Usage modes

The two binaries are loosely coupled, Unix-tool style: each is useful alone, and the only thing binding them at runtime is a shared file format (`.forgectl.db`) plus a handful of optional subprocess calls, not a compiled dependency in either direction (see [Dependency direction](#workspace) and [Coupling, precisely](#coupling-precisely) below). They can be adopted at three independent levels: **forgectl alone**, **workctl alone**, or **forgectl plus workctl**. Which one fits depends on whether an existing agent harness (Claude Code, say) is already your home base, whether you just need a flow/vendor runner with your own notion of "what's next," or whether you want an unattended loop that owns the whole cycle.

### forgectl standalone — home base is an existing harness

If Claude Code (or another agent harness) is already how work gets organized, forgectl can be adopted purely as its plan/state layer, with no workctl involved at all. Three ways this shows up:

- **a) Custom skills that shell out to `forgectl`.** A Claude Code skill's actions are just shell commands, so a skill can call `forgectl show-ready`, `forgectl select-next`, `forgectl set-status`, and so on to read and mutate the DAG as part of an ordinary session. This is a skill *file* (markdown + instructions read by Claude Code), which is a different mechanism from a workctl "skill" (a registered flow, run — not spliced as text — wherever another flow references it) — see [Skills are flows](#skills-are-flows) below.
- **b) A Claude Code plugin that designates forgectl as the way to organize work.** Instead of one bespoke skill, a plugin can register forgectl-aware commands project-wide, so any session in a repo with the plugin installed treats `.forgectl.db` as the source of truth for what to build next. Built at [`plugins/claude/forgectl`](plugins/claude/forgectl) — a private plugin, discoverable only through this repo's own local marketplace (`.claude-plugin/marketplace.json` at the repo root, not published anywhere; see the plugin's README for `/plugin marketplace add`/`--plugin-dir` install options) — bundling a skill that teaches the forgectl loop (pick work, record git/CI reality, check merge-readiness, merge — no PRs, no GitHub-side review) and `/forgectl:status`/`next`/`add`/`spec`/`replan`/`done`/`backup`/`loop` commands (`loop` runs one bounded turn of the interim continuous loop, see the note on workctl below). `merge-feature` itself pushes forgectl's configured trunk branch (`show-default-branch`) to `origin` after a successful merge (opt out with `--no-push`), so GitHub stays a backup mirror rather than a review gate — this used to be a separate plugin `PostToolUse` hook, folded into `merge-feature` so it fires for every caller (including `workctl` subprocesses), not just Bash commands Claude runs directly. Support for vendors other than Claude Code here is a later step — the plugin mechanism itself is Claude-Code-specific, unlike the vendor-agnostic [Agent vendors](#agent-vendors) below.
- **c) Adhoc REPL work against `forgectl shell`.** A human, or an agent in an interactive session, can use the [interactive shell mode](#interactive-shell-mode) to sort, reorder, annotate, and add to forge state by hand, while a separate autonomous loop — `workctl loop`, or something else entirely — drives the actual feature work elsewhere against the same DB. Because forgectl doesn't know or care what's on the other end, this kind of adhoc curation and an unrelated automated loop can share one `.forgectl.db` without either needing to know about the other — they just can't write concurrently (see [Data flow between the binaries](#data-flow-between-the-binaries)).

### workctl standalone — a flow/vendor harness with no forge involved

workctl can run with no `forgectl` binary on the machine at all. At the Cargo level `workctl` links `forge-core`, `forge-flow`, `forge-supervisor`, `forge-agent`, and — since `run:` steps landed — `forge-ci`, for the one type `forge_ci::exec::RunExecutor` and nothing else (see [Dependency direction](#workspace)) — never the `forgectl` crate — and confines its DB use to the `vendors`, `flows`, and `flow_executions` tables. A missing `--db` file just loads as an empty `Database`, so there's nothing to run first to bootstrap one.

What this gets you without forgectl:

- **Flow and vendor management is untouched.** `workctl flow register/list/show/versions/approve/rollback`, `workctl flow start/advance/auto`, `workctl vendor add/list`, and `workctl sandbox` never reference the forge — they only read/write the tables above.
- **`workctl work --feature <id>`** (an explicit `--feature`, and none of `--sync`/`--worktree`/`--merge`) skips `Database::select_next()` and every forge shell-out — it just needs *some* feature record already sitting in the shared DB. Nothing requires that record to have been put there by `forgectl`; anything that writes a valid `forge_core::Database` file works.

What you give up by staying standalone: DAG-based work selection (`select_next()`, used when `--feature` is omitted), worktree isolation (`--worktree`), and git/CI-derived readiness (`--sync`, and merge gating via `--merge`) — all three are forge features, described under [forgectl standalone](#forgectl-standalone--home-base-is-an-existing-harness) above and in [Coupling, precisely](#coupling-precisely) below. Own that yourself, or reach for the next mode.

### workctl + forgectl together — a headless supervisor closing the whole loop

If the goal is unattended, end-to-end automation — a loop that selects work, drives an agent, and verifies the result with no human in it, rather than "Claude Code with forge state on the side" — that's workctl pointed at a real forge. `workctl work`/`workctl loop` (below) delegate the actual coding to a headless agent CLI, which can be Claude Code itself (via the `claude` vendor preset) or another registered vendor, and delegate work selection, worktrees, and readiness back to `forgectl`.

> **Not yet in operation.** workctl is not yet dogfoodable on this repo. Until `workctl-continuous-loop` and `workctl-resumable-workers` land, the unattended loop is the interim stopgap described in the note on the "Why workctl on top of forgectl?" section: the vendor plugin surfaces (claude/codex/opencode entries, each a bounded turn re-invoked by an OS scheduler) driving forgectl primitives, tracked as `plugin-loop-stopgap` in the plan and retired when workctl passes dogfooding.

Adopting this combined mode is a different integration shape than either standalone mode, and it comes with prep work they don't need:

- **A skill is a registered flow, not a file.** There's no separate skill type or directory — `@skill:<id>` in a step's prompt runs the flow registered under `<id>` to completion and splices in its output (see [Flow control](#flow-control) and [Skills are flows](#skills-are-flows) below). Bringing existing Claude Code skills into a workctl loop means porting their content into a registered flow (a single-step one, typically) and porting the surrounding procedure into flow YAML with `expect`/`branches`/`goto`, since it's workctl — not the agent — that owns routing between steps once the loop is unattended.
- **Isolation is containers, not the host.** `workctl work`/`loop` refuse to run unsandboxed unless told to with `--no-sandbox`; the default path requires a Docker image containing the agent CLI (see [Sandboxing](#sandboxing) below). Neither standalone mode above needs this, since a human-supervised session isn't being run unattended.

#### Coupling, precisely

The earlier table still holds: standalone forgectl treats the forge as a library/CLI that any harness — including a human typing into a shell — can call into, and standalone workctl treats the flow/vendor layer as usable with no notion of a forge at all. Put together, the coupling between them is intentionally thin and comes in two distinct forms, neither of which is a compiled dependency:

- **Library-level**: both binaries link `forge-core` for the DB format, and both now link `forge-ci`. The harness links it for exactly one type — `RunExecutor`, which runs a `run:` step's commands (`grep -rn forge_ci workctl/src` is one line) — because the step engine is shared and reimplementing `run:` in the harness would be a second opinion about which kinds exist. Two consequences worth stating plainly: `workctl` reaches `forge-git` transitively through it, since spawning a command *is* `forge_git::run_in("sh", …)`; and it still names no `forge-git`, no `forge-workflow` and no `forgectl` dependency of its own, so it derives no readiness and no verdict. It's coupled to the shared, inference-agnostic data model plus that one deterministic executor — not to the forge binary, and not to anything that decides what is true.
- **Process-level, and entirely opt-in**: `workctl work`/`loop` shell out to a binary named by `--forge` (default `"forgectl"`) for exactly three things — `ensure-worktree`/`find-worktree`/`cleanup-worktrees` behind `--worktree`, `sync-all` behind `--sync`, and `merge-feature` behind `--merge` — plus `select_next()` reading forge-populated `features`/`groups` when `--feature` is omitted. None of these run unless asked for; swapping `--forge` to point at anything that implements the same handful of subcommands works exactly as well, which is the point of shelling out instead of linking.

## Workspace

The codebase is a Cargo workspace (root `[workspace]` with `members = ["crates/*", "workctl"]`):

| Crate | Path | Purpose |
|---|---|---|
| `forge-core` | `crates/core` | Pure data model, persistence, DAG algorithms, condition evaluation — near-zero *process* I/O (file persistence of its own database is in scope; spawning git, CI, or any other external command is not, with one allowlisted exception: `ssh-keygen`, for key generation and signature verification in `node.rs`/`pairing.rs` — see `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`) |
| `forge-git` | `crates/git` | Git operations via `std::process::Command` — branch, worktree, fetch, rebase |
| `forge-ci` | `crates/ci` | CI suite, review checks — shells out to user command |
| `forge-workflow` | `crates/workflow` | Orchestration: syncs feature state from git + CI into DB |
| `forge-flow` | `crates/flow` | YAML flow definitions, step execution (control plane); branch conditions re-exported from `forge-core` |
| `forge-supervisor` | `crates/supervisor` | Supervises the auto-loop: spawn, backoff restart, tick timeout |
| `forge-agent` | `crates/agent` | Spawns headless agent CLIs (Claude Code, Codex, …) and extracts replies |
| `forgectl` | `src/lib.rs` | Forge CLI: features, groups, CI, selection, worktrees, tick |
| `workctl` | `workctl/src/main.rs` | Harness CLI: flows (skills included — see [Flow control](#flow-control)), vendors, supervisor |

The forge CLI lives in a **library** (`src/lib.rs`, exposing `run()`) with one thin binary over it: `forgectl` (`src/main.rs`). It used to ship a second, `fctl` (`src/bin/fctl.rs`), as a short alias; retired once every self-description the tool emits — the version banner, clap's usage output, every capability refusal — turned out to already say `forgectl`, so the alias was teaching agents a name the binary did not actually answer to.

**Dependency direction**: `core ← git`, `ci ← workflow ← forgectl`, `flow ← ci`, `ci ← workctl`. `core ← flow ← workctl`, `core ← agent ← workctl`, `core ← supervisor ← workctl`. No circular dependencies.

Two of those arrows are newer than the rest, and both follow from `run:` being a step kind `forgectl` executes. What this replaced was a flat "`forgectl` does not depend on `forge-flow`, `workctl` does not depend on `forge-ci`" — true until a deterministic step kind existed, and false the moment one did, so what each arrow does and does not buy is written out instead:

- `flow ← ci`: `forge-ci` reads a step definition with `forge_flow::parse_flow_yaml`, because `forgectl ci-exec` is handed one step and the way to write a step down is the flow dialect this project already parses. `forgectl` therefore depends on `forge-flow` **transitively** (`cargo tree -p forgectl` shows it under `forge-ci`). It still does not depend on `forge-supervisor` and still links no `forge-agent`, no vendor and no model code, which is what the old sentence was standing in for; the boundary itself is now enforced in code rather than by a dependency list, in `forge_ci::exec::RunExecutor::supports` — `forgectl` runs `run` steps and refuses `prompt` steps.
- `ci ← workctl`: the harness executes both kinds, so it composes that same `RunExecutor` with its vendor call. `workctl` names no `forge-git` and no `forge-workflow` dependency of its own; `cargo tree -p workctl` does show `forge-git` under `forge-ci`, since spawning a command is `forge_git::run_in`, and that call is the whole of the harness's reach into it. Nothing that judges a feature comes with it: `forge-workflow` stays out, and `workctl` still shells out to `forgectl` for everything that decides whether work is done — see [Coupling, precisely](#coupling-precisely).

### Data flow between the binaries

### Concurrent writers

Every save rewrites the whole file, so a process that loaded a database, worked for a while, and then saved would silently discard anything another process wrote in between — and `workctl loop` holds one open for minutes.

`load` records the file's (mtime, length); `save` refuses if that has changed, naming the reason. Readers are not blocked and no lock is held: the check turns a silent lost update into an error, which is what the "not meant to run concurrently" note previously left to good behaviour. A database that was never loaded, and a process saving repeatedly over its own writes, are both unaffected.

Both binaries read and write the **same database file** (`.forgectl.db` by default, overridable with `--db`) via `forge_core::Database::load`/`save`. `forgectl` owns the schema; `workctl` calls `forge-core` directly rather than shelling out, and confines itself to the `vendors`, `flows`, and `flow_executions` tables (there is no separate `skills` table — a skill is just a flow, see [Skills are flows](#skills-are-flows)). Because each process loads, mutates, and saves the whole DB, the two are not meant to run concurrently against one file.

```
        ┌──────────┐   plan state    ┌──────────┐
        │ forgectl │ ───────────────▶│          │
        │ (forge)  │◀─────────────── │ .forgectl│
        └──────────┘  features,      │   .db    │
                      groups, gates  │          │
        ┌──────────┐                 │(forge-   │
        │ workctl  │ ───────────────▶│  core)   │
        │(harness) │◀─────────────── │          │
        └──────────┘  flows,         └──────────┘
             │        vendors, executions
             ▼
   spawns headless agent CLIs
   (claude / codex / opencode)
```

`forge-core` contains four modules:
- `model` — enums: `FeatureStatus`, `GateVerdict`, `FeatureKind`
- `types` — structs: `Feature`, `Group` (recursive: children are `Feature`s or nested `Group`s, done-ness via a `CompletionRule`), `GroupChild`, `ParallelGroup`, flow types (`FlowStep`, `FlowBranch`, `RegisteredFlow`, `FlowVersion`, `FlowExecution`), governance types (`Budget`, `Spend`, `SpinCheckConfig`, `HaltReason`), `HumanFeedback`
- `db` — `Database` struct, CRUD methods, persistence (bincode), sync bridge methods
- `dag` — graph algorithms: cycle detection, topological sort, ready features, merge readiness, audits
- `conditions` — deterministic condition evaluation for flow branching, and the only implementation of it in the workspace (`forge-flow` re-exports this one)

## Data Model

```
FeatureStatus
  proposed -> specced -> in-progress -> coded -> qa -> merged
                                                  \-> wontfix

GateVerdict
  pass | advisory | fail | blocker | none

FeatureKind
  feature | dev-scout | chore

Feature
  id:                    String
  problem:               String
  branch_name:           String
  status:                FeatureStatus
  acceptance_criteria:   Vec<String>
  test_plan:             Vec<String>
  agent_handoff:         String

  -- dependency graph --
  dependencies:          Vec<String>     // feature IDs this depends on
  parallel_safe:         bool            // eligible for speculative development (default: false)
  parallel_group:        Option<String>  // named group within its containing Group
  kind:                  FeatureKind
  risk:                  u8              // 1-10
  expected_touchpoints:  Vec<String>     // files/modules expected to change
  test_surfaces:         Vec<String>     // where behavior is testable

  -- local branch state --
  branch_sha:             Option<String>   // HEAD SHA of the feature branch
  draft:                  bool             // local draft flag (default: true)
  mergeable:              bool             // from git merge-tree dry-run
   branch_behind:          bool             // feature branch is behind main
   bumped_now:             bool             // bypass group ordering for selection
   adhoc:                  bool             // created from adhoc exploration, not yet integrated

  -- claim/lease --
  claimed_by:              Option<String>   // caller currently holding this feature
  claimed_at:              Option<u64>      // unix seconds; lease expires after CLAIM_LEASE_SECS

  -- CI state --
  ci_checks_green:        bool
  ci_tests_collected:     u32
  ci_tests_executed:      u32

  -- review/gate state --
  review_verdict:         GateVerdict
  review_head_sha:        Option<String>   // stale if != branch_sha
  spec_quality:           Option<String>

GroupChild
  Feature(String)                        // a feature id
  Group(String)                          // a nested group id

CompletionRule
  AllChildrenDone                        // done iff every child is done (vacuously true for zero children)
  AnyChildDone                           // done iff at least one child is done
  NOfM(u32)                              // done iff at least N children are done

Group                                    // recursive — what used to be Phase and Release
                                          // are just two conventional depths of this one type
  id:                    String
  name:                  String          // human-readable (e.g. "Identity foundation")
  goal:                  String          // what this group achieves
  children:              Vec<GroupChild>
  depends_on:            Vec<String>     // group IDs this group waits on
  completion:            CompletionRule
  parallelizable:        bool            // can Feature children run concurrently?
  serialization_reason:  Option<String>  // why not parallelizable
  parallel_groups:       Vec<ParallelGroup>
  scout_feature_id:      Option<String>  // optional dev-scout feature

ParallelGroup
  name:                  String          // e.g. "identity-foundation/additive-1"
  feature_ids:           Vec<String>
  depends_on:            Vec<String>     // feature IDs (scout seams etc.)

SelectRecord
  feature_id:            String
  branch_sha:            String
  timestamp:             u64             // unix seconds

Database
  features:              HashMap<String, Feature>
  groups:                HashMap<String, Group>
  select_history:        Vec<SelectRecord>   // last N selections for spin detection
   remediation_attempts:  HashMap<String, u32>  // per-feature attempt counter
   vendors:               HashMap<String, RegisteredVendor> // headless agent CLIs
   flows:                 HashMap<String, RegisteredFlow>  // flow definitions — a skill is just a flow, see Flow control
   flow_executions:       HashMap<String, FlowExecution>   // running flow state — budget/spend/feedback live here too
   ci_command:            String              // deprecated: the pre-config-layering CI command, read-only (see Configuration)
   default_branch:        String              // deprecated: the pre-config-layering trunk, read-only (see Configuration)
```

### How the waterfall works

There is no explicit "waterfall" entity. The execution order is the **implicit result** of the dependency DAG:

1. **Inter-group ordering**: `Group.depends_on` creates a topological order among groups. Group B cannot start until Group A (which B depends on) is complete, per A's own `CompletionRule`.

2. **Intra-group ordering**: Feature `dependencies` creates a per-group DAG. Feature Y cannot start until all features it depends on are closed.

3. **Loop selection**: The auto loop picks 1 primary + N speculative features. Only groups eligible to directly hold a feature — those with no nested-`Group` children, i.e. what used to be exclusively "phases" — participate in this ordering; a group of groups (what used to be a "release") never did either:
   - **Primary**: First feature (in plan order) whose dependencies are all closed and whose group is not blocked — or, when anything eligible carries `bumped_now`, that whole set, which is the one way the head of a wave holds more than one feature. Touchpoints do not enter into either case: plan order owns this pick, declared or not, and two `bump-now` features that name the same file are still both handed out.
   - **Speculative**: A feature that is eligible on the same rules as the primary, is `parallel_safe = true`, sits in a **different group from the primary** (`dag.rs`, `select_batch_with_skips`) — same-group work lost the primary slot on plan order, and running it alongside the winner is what that order said not to do — and whose `expected_touchpoints` are disjoint from every pick already in the wave — the head and each speculative pick accepted before it, so the speculative part of the wave is pairwise disjoint rather than merely clear of the primary. An empty `expected_touchpoints` is refused rather than passed: it is the absence of the evidence disjointness would be read off, and `add-feature` leaves it empty whenever nobody passes `--touchpoints`. Each refusal is reported by candidate and reason — `select-batch` and `tick` both print a `SKIP <id>: <reason>` line — and the reason carries the shared paths when both sides declared and names the empty declaration when one did not, since a refusal for blindness has no shared path to report. So a narrow wave says why it is narrow.

4. **Scout model**: A `dev-scout` feature creates decoupling seams (interfaces, stubs). Only features that consume those seams list the scout in their `dependencies`. Unrelated siblings in the same group are selectable immediately.

### Expand-Migrate-Contract

Phases follow a parallel-change pattern across boundaries:

- **Expand** (additive): New columns, endpoints, modules — `parallel_safe: true`
- **Migrate** (adoption): Update consumers to use new surfaces
- **Contract** (deprecation): Remove old interfaces

### Status lifecycle

```
proposed -> specced -> in-progress -> coded -> qa -> merged
                                           \-> wontfix
```

`merged` and `wontfix` are terminal, reachable from any non-terminal state, and are the only statuses ever hand-set — `merged` by `merge-feature`, `wontfix` by `set-status <id> wontfix` (the *only* status `set-status` still accepts; every other target is rejected with a pointer at what to run instead). A feature is "done" when status is `merged` or `wontfix`.

Reaching either one moves the feature's file out of `features/` and into
`archive/<YYYY>/<MM>/features/<id>.yaml`, partitioned by the month it completed
in, in the same commit as the transition that caused it. The move is a pure
move: the same id, the same schema, and the same bytes plus the two keys that
record *that* it happened (`outcome` and `completed_at`). `reopen <id>` is the
inverse for `wontfix`, and it gives back the file it started with.

#### Completion facts on client surfaces

Completion time is a stored plan fact, not something a client should recover
from git. For each done feature, `export` and `show-plan --json` expose
`completed_at` (Unix seconds), `completion_outcome` (`merged` or `wontfix`),
`completion_source` (`established`, `guessed`, or `unknown`), and
`completion_resolution` (`exact` or `month`). Unfinished features omit the
four fields. The older `archived_at` field remains in exports for compatible
readers, but it describes where the record is filed; new clients should use
the completion fields for the event itself.

The value comes from the single completion-date policy in `Dates::resolve`.
That resolver first preserves a date already pinned by this process or stored
in the archive, then asks the recorded merge commit and the trunk merge
subject. When no source can establish a merged feature's time, its final plan
HEAD/clock fallback is marked `guessed`; the marker is retained with the date,
so a later reader does not promote a fallback into an established fact.

Resolution is separate from provenance. A thawed archive record supplies its
stored instant and therefore has `exact` resolution. A dormant record for
which only the `archive/YYYY/MM` slot has been read supplies only that month
and has `month` resolution; its source is `unknown` until the file reveals
whether the exact value was established or guessed. Clients must render the
month-resolution value as a month, not as an invented midnight on its first
day. `show-feature` follows the same rule when it prints a completion date.

**`wontfix` is a verdict, not a delete.** It says a decision was taken about
real work: the record stays, `archive-status` counts it, and `reopen` undoes the
decision. A record that should never have existed — a mistyped id, a throwaway
from exercising the CLI, a duplicate filed by two sessions — is not a decision,
and marking it `wontfix` makes both of those answers about work nobody planned.
`remove-feature <id>` is the verb for that one: it deletes the file in a single
commit that names it, so the plan repository's own history is the undo.

That split is what keeps a load proportional to open work. `plan::load` reads
every active file and only the *directory names* under `archive/`, putting a
stub in the map for each archived id — enough for `feature_deps_closed` and
`group_complete`, which is all the DAG ever asks of finished work, and not one
archived file opened. The commands that need the record itself — `show-feature`,
`plan-position`, `export`, `reopen` — go back for that one file by name.

Reading one back does not make it writable. A read replaces the stub with the
real record and stops there; the file stays out of the projection and out of
the save's baseline, so the save that follows leaves it byte for byte as it
found it. Only a *mutation* — `reopen`, or any `set-*` aimed at an archived id
— admits the record to the projection, which is where it is re-emitted from the
model and where the archive move becomes a rename. Without that split an `forgectl
export` would rewrite every archived file this build's emitter did not itself
produce, and relocate any whose `completed_at` disagreed with its directory.

Every non-terminal status is **derived**, not hand-advanced. `dag::recompute_status(feature, now)` re-evaluates it from the feature's own fields, first match wins:

1. `acceptance_criteria` empty and no `branch_sha` yet -> `proposed`.
2. Claimed with an unexpired lease -> `in-progress`.
3. No `branch_sha`, **or** a branch that is still `draft` (no commits of its own) -> `specced`.
4. A `branch_sha` with real commits (`!draft`), but CI/review aren't both green *and* fresh against that exact SHA -> `coded`.
5. Otherwise (commits exist, CI is green and fresh, review is acceptable and fresh) -> `qa`.

**A live claim is the only thing that says work is underway.** Rule 3 used to
read the other way — a `branch_sha` with a draft branch derived `in-progress` on
its own — and that made an abandoned branch indistinguishable from an active
one, because `draft` means `ahead == 0`: the branch has no commits. The fact
that most strongly says nobody has done anything was being read as somebody is
working, and the state had no exit, since `release-claim` deliberately leaves
status as found, `set-status` accepts only `wontfix`, and every `sync-*`
re-derives the same value. A feature sat `in-progress` with no worker and no
commits, offered by `select-batch` the whole time.

The cost is real and worth stating: work started without a claim now reads as
`specced` until it has a commit. That is the honest reading — the ledger does
not invent a worker it has no evidence for — and it is why claiming is the
worker's own responsibility rather than something `ensure-worktree` does for
them.

A branch that is gone and left no merge marker has its `branch_sha` cleared
rather than kept: an unmerged feature's pointer to a deleted branch is stale,
not historical, and leaving it in place meant deleting the branch was not a way
to correct a record that pointed at it. A *merged* feature keeps its SHA, which
is the record of what landed.

This deliberately does **not** go through the forward-only transition check: it's reading reality back, not an agent hand-stepping status, so it may legitimately move a feature backward too (a rebase that makes CI stale can drop a `qa` feature back to `coded`). It runs at the end of `sync-branch` (enough is known there to separate proposed/specced/in-progress) and again at the end of `sync-all`/`sync-all-features`, after CI and review have all run — only then is there enough fresh state to potentially reach `coded` or `qa`. Either call reports a `status: X -> Y` line when it actually changes something.

A group is done per its `CompletionRule` evaluated over its direct children, recursively — a `Feature` child is done via its status, a `Group` child is done via its own completion rule. This is what used to be two separate rules ("a phase is complete when all its features are done", "a release is complete when all its phases are done") — the same `AllChildrenDone` rule, now expressed once and applying at any depth.

### Claims and leases

`claimed_by`/`claimed_at` record who currently holds a feature and when they took it — what keeps two concurrent sessions (or a human and an agent) from being handed the same feature by `select-next`/`select-batch`. A claim blocks every caller except the one holding it; it stops blocking once its lease (`CLAIM_LEASE_SECS`, 4 hours — long enough for a real single-session run, short enough that a crashed or abandoned session doesn't block a feature indefinitely) has elapsed, at which point it's selectable by anyone again, including the original caller.

`select-next --claim` and `select-batch --claim` (only the primary pick, not the speculative ones — those stay open for whoever actually selects them) are how a caller actually takes a feature: on a successful selection they stamp `claimed_by`/`claimed_at` for the resolved caller (the agent id — see [Node identity](#node-identity)) and advance status to `in-progress` — but only if the feature hasn't started yet (`proposed`/`specced`); reclaiming or resuming a feature already at `coded` or further never regresses it. A plain select (no `--claim`) stays a pure read, same as before. `show-ready` filters out anything currently claimed by someone else, so a feature another caller holds doesn't look available; `status-summary`'s raw ready count does not filter by claim — it's meant to answer "how much is left", not "what can I personally start right now".

`claim <id>` and `release-claim <id> [--force]` are the same two acts without the selector attached. `claim` exists because every other way to take a feature picks the feature for you: `select-next` and `select-batch` take no id, and `tick`/`auto-loop` choose for themselves, so an operator fanning out across a wave they picked by touchpoint — the method the workflow skill prescribes, and one `select-batch` computes only for the wave it proposes itself — could reach their features only by claiming everything ahead of them in the ready order first. On 2026-08-24 three features were worked in parallel worktrees while the ledger showed all three unclaimed; the workaround was hand-writing `claimed_by`/`claimed_at` into `<store>.git/forgectl/derived.json`. `claim` stamps the same two fields `--claim` does, on the same terms (no regression past `in-progress`), and refuses — exit 6, nothing written — when someone else's lease is still live, naming the holder and the time left. Finished work is refused too: a claim on a merged feature is the state releasing-on-merge exists to prevent.

`release-claim` is the deliberate exit from a claim. Before it, the only two ways out were `merge-feature` and the lease running out, so an agent that ended a session without finishing left its feature locked to itself for four hours. It clears both fields and leaves `status` exactly as found — giving up the claim is not giving up the work, and a feature that reached `coded` still reads `coded` with nobody holding it. Releasing what nobody holds exits 0 (the caller asked for a state that already obtains); releasing a claim somebody else still holds is refused without `--force`, while an expired one needs no force, because it was blocking nobody. "Somebody else" is decided by comparing agent ids, so for a caller that named no agent it includes the `forgectl` process it was a minute ago — see [Node identity](#node-identity). Neither command is subject to the dirty-trunk refusal below: they hand out no work and create no branch or worktree.

**Claiming is the worker's job, not the forge's** (operator ruling, 2026-08-24). `ensure-worktree` stays a pure git operation and takes no claim, so "a worktree exists but nobody claimed it" is a real state — which is why `worktree-status` names each worktree's claim state beside git's own verdict on it, and why a missed claim is meant to be caught by a guard reading that, not by a command claiming as a side effect.

### Node identity

Per `docs/technical/multimaster-forge.md` §7. A node's identity is **one Ed25519 key**, generated by `forgectl node init` and living at `node.key_path` (default `~/.config/forgectl/node.key`). Implementation: `crates/core/src/node.rs`.

- **The node id is the key's SHA-256 fingerprint** — the same 32 bytes `ssh-keygen -lf` prints, spelled as 64 lowercase hex characters. Hex rather than OpenSSH's `SHA256:<base64>` because a node id is a path segment: it sits before a `/` in an agent id, and §2 puts it inside `refs/forge/<node-id>/claim/<feature-id>`, and OpenSSH's base64 alphabet contains `/`. `forgectl node show` prints both spellings so an operator can match one against the other.
- **The human label is an alias**, never the id. `node.label` in the global config; nothing compares it, nothing keys off it, and `node show` says so on the line that prints it.
- **The agent id is `<node-id>/<agent-name>`.** The name half is the `agent_name` config key — `$FORGECTL_AGENT` is its environment layer, a global `agent_name:` is this node's default — and when *neither* names anything the name half is a **per-process nonce** (`anon-` plus 16 hex characters from `/dev/urandom`). That is what closed the `unidentified` gap: two anonymous sessions used to resolve to one literal, so a claim by the first excluded nobody and the second was handed the same feature. Two processes now cannot share an agent id, so the collision is structurally impossible rather than discouraged.
- **The same key is the ssh key and the signing key.** One secret, three jobs — peer traffic (`ssh -i <key> -o IdentitiesOnly=yes`, printed by `node show`; the public line is what a peer puts in `authorized_keys`), git's native `gpg.format=ssh` signing of this node's plan and CI commits, and the namespace half of every agent id. No second identity system to keep in sync.
- **Single-player needs no key, and claims changed anyway.** Nothing in forgectl creates a key except `node init`, and nothing requires one: with no key, selection, merges and saves behave exactly as they did, commits are unsigned, and an agent id is the bare name half. Claims are the exception, and it is the bullet above seen from the other side. An unnamed caller is now a *process*: a second unnamed `forgectl` on this node is refused a claim the first still holds, and — because `release-claim` and a lease refresh compare the same agent id — an unnamed caller cannot release or refresh its own claim from a later process either, since every `forgectl` invocation is a new one. `release-claim --force` is the way out, and naming yourself with `$FORGECTL_AGENT` or a global `agent_name:` is the way to not need it. `merge-feature` releases a claim without asking whose it is (`dag::release_claim`), so a merged feature is never stuck. Running `node init` early is what makes a later `node join` a config change rather than a re-identify.

**Signing is attribution, not defense.** This is the property most easily assumed the other way round, so it is stated here, in `crates/core/src/node.rs`'s module docs, in `node::SIGNING_IS_ATTRIBUTION`, and in `forgectl node show`'s own output. A signature records *which node* produced a plan or CI commit. It does not decide whether that record is believed: per §10, a CI result from a peer is trusted exactly as much as a local one, and the only gate is **admission** — an operator pairing a node into the fleet. Nothing verifies one: `git verify-commit`, `--verify-signature`, `%G?` and `gpg.ssh.allowedSignersFile` are greppable in the workspace only where this paragraph, `node.rs`'s module docs and one plan-store test comment name them in order to say they are unused. Exactly one function reads a signature back at all — `node::signature_carries_key`, which is `cfg(test)` and answers *which key signed*, so that the plan-store test can tell this node's signature from any other node's. A signature that cannot be made therefore costs the attribution and nothing else: `record_one_commit` retries the commit unsigned and says so on stderr, rather than failing the save.

Admission and discovery — `node pair`, `node join`, the roster, the `git-serve` forced command — are §7's other half and are not implemented. `forgectl node` ships `init` and `show` only.

### Dependency cycles

Adding a feature dependency that would create a cycle is rejected (`has_cycle`, a DFS from the dependent feature through its transitive dependency graph). The same DFS shape exists for groups — `has_group_depends_cycle` over `Group.depends_on` edges, and `has_group_containment_cycle` over `Group` nesting itself (a group cannot contain itself, directly or transitively) — but group mutations don't preventively reject a cycle; `validate-group`/`audit-groups` is what surfaces one, matching how feature-dependency cycles are only ever caught by `validate-feature`, not blocked at `add-dependency` time. The one exception is direct self-containment (`group-add-child a a`), rejected inline since it's a free check and never legitimate.

### Derived group parents

There is no stored parent pointer (no `Phase.release_id` equivalent). A group's parent(s) are derived on demand by scanning `Database.groups` for any group whose `children` lists it — `Database::group_parents`. `group-add-child`/`group-remove-child` only ever touch the child list on one side, so there's no bidirectional link to keep in sync (the old `Phase.release_id`/`Release.phase_ids` pair required exactly that, in both `release-add-phase` and `release-remove-phase`).

## Persistence

- **Format**: Bincode (binary, not human-readable), pinned to `=1.3.3`.
- **File**: Single file, default `.forgectl.db`, configurable via `--db <path>`.
- **Write strategy**: Every mutating command saves immediately after execution.
- **Atomicity**: Writes go to a temp file (`<db>.tmp`), then `fsync`, then `rename` over the target. A crash mid-write leaves the old file intact.
- **Read-only commands**: Do not touch the database file.
- **Startup**: If the DB file exists, it is loaded. If it doesn't, a fresh empty database is created. A missing file is not an error.

### Schema versioning

Every saved file begins with the magic `FORGEDB\0` and a little-endian `u32` schema version, followed by the bincode payload.

`SCHEMA_VERSION` in `crates/core/src/db.rs` is a **monotonic integer — increment it on every change to a persisted type**: a new field, a changed type, a renamed variant. Bincode is positional and not self-describing, so a build reading a mismatched file does not fail cleanly on its own; this integer is what makes it fail cleanly.

| File | Result |
|---|---|
| Same version | Loads |
| Newer version | Refused: "Upgrade forgectl" |
| Older version | Refused: no migration exists yet |
| No magic (pre-versioning) | Refused: layout unknown, would decode as garbage |

Migrations are not implemented at the bincode layer. When one is needed there, dispatch on the version in `check_header` rather than refusing.

**A load failure is fatal, by design.** A *missing* file already loads as an empty database, so an error always means the file exists and cannot be read. Both binaries exit non-zero rather than continuing — otherwise the next mutating command would save an empty database straight over the user's real one.

**`export`/`import` is the practical way around a version bump**, and does not need a bincode migration to work. `export` writes `{"schema_version": N, "db": {...}}` as JSON. `import <file>` (or stdin) parses that back into a `Database` and saves it in the *current* binary's bincode format — `import` runs before the normal database load in `run()`, specifically so it still works when the on-disk file is the wrong version to load normally. The feature entries also carry the additive completion contract described above: `completed_at`, `completion_outcome`, `completion_source`, and `completion_resolution`. Import retains those facts when they are present and still accepts an older envelope that has only `archived_at`. A schema-version mismatch between the export and the running binary is not a hard refusal: JSON, unlike bincode, tolerates a field-removal bump on its own (extra keys are ignored), and a field-addition bump succeeds as long as the new field carries `#[serde(default)]` — which is why every field added *after* `claimed_by`/`claimed_at`/`ci_head_sha` should carry it too, going forward. Deserialization failure is the actual arbiter; a version mismatch just gets a printed note, not a refusal. `import` still refuses to silently clobber an existing file without `--force`.

### Schema constraint: no self-describing types

Bincode is **not self-describing** — it cannot deserialize types whose `Deserialize` impl calls `deserialize_any`. The practical consequence: **never put a `serde_json::Value` (or any similarly dynamic type) in a persisted struct.** It serializes without complaint and then fails on the *next* load with `Bincode does not support the serde::Deserializer::deserialize_any method`, taking the entire database with it — every table, not just the offending field.

Store dynamic JSON as a `String` of raw JSON text and re-parse on demand. `FlowExecutedStep::parsed` does exactly this, and `persistence_roundtrip_after_json_flow_step` in `crates/core/src/db.rs` guards against a regression.

### Crash safety

| Scenario | Data loss |
|---|---|
| Clean exit | None |
| SIGINT (Ctrl+C) | None (last mutation was saved) |
| SIGKILL / OOM kill | None (last mutation was saved) |
| Crash during write | None (atomic rename) |

## Configuration

Settings are **files, not database writes** — split in two along the line between what a project is and what an operator's machine is, per `docs/technical/multimaster-forge.md` §4. The resolver is `crates/core/src/config.rs`.

| File | Scope | Committed | Holds |
|---|---|---|---|
| `.forgectl.yaml` at the code repo root | project | **yes** | `trunk`, `ci.command` / `ci.capabilities` / `ci.workflow` / `ci.required_checks` / `ci.image` / `ci.env` / `ci.docker_args`, `sandbox.image`, `peers`, `arbiter`, `forge_protocol_version`, `plan_path` |
| `$XDG_CONFIG_HOME/forgectl/config.yaml` (`~/.config/...`) | operator + node | never | `node.key_path` / `node.label`, `agent_name`, `sandbox.image`, `state_dir`, `credentials.env`, `cluster.secret_env`, `logs.*`, `capability_grants` |

The project file is committed rather than local because the requirement is multi-host: a fresh clone on a new node has to find the same trunk, the same image and the same peers without being told separately. Log retention (`logs.retention_days`, `logs.grep_horizon_days`, `logs.compress_beyond_horizon`) is operator-scoped because it describes this node's disk, not the project.

**Secrets are in neither file.** Both hold *pointers* — the name of an environment variable, never its value — which is git's own `.gitmodules`-plus-credential-helper split. A `credentials.env` entry containing `=` is refused.

**Precedence**: CLI flag → environment (`FORGECTL_TRUNK`, `FORGECTL_CI_COMMAND`, `FORGECTL_DB`, `FORGECTL_AGENT`, …; an empty value counts as unset) → project file → global file → built-in default. Every resolved value carries the layer that supplied it, which is what `show-ci-command`/`show-default-branch` print on **stderr** — their stdout stays the bare value, because the plugin's hooks parse it.

**A key valid in only one layer is refused in the other**, by name and with the reason, rather than ignored: a `trunk:` in the global file is a setting that silently does nothing on a machine whose operator believes they set it. Unknown keys are refused too, at this build's format version and **at any depth** — `ci.comand` is named by its full path, because serde drops a field it has never heard of without a word and the writer re-renders the whole struct. A file declaring a *newer* `format_version` still loads (unknown keys ignored, nested ones included) but becomes unwritable, the same asymmetry the plan store applies.

**Which repo, and which store.** The project file belongs to the working tree the command is run in — `git rev-parse --show-toplevel`, so an agent in a linked worktree reads its own branch's file — with one exclusion: the plan checkout is a working tree too, and standing in `ctl.plan` resolves to the code repo it is the ledger for, not to itself. Outside any working tree (`forgectl --db /srv/x.plan` from `/tmp`) the store names the repo instead, by inverting the sibling rule. `plan_path` is resolved by `config::plan_store_path`, which **both** binaries call, so `forgectl` and `workctl` in one directory cannot end up editing two different ledgers.

**A repo with no `.forgectl.yaml` works with defaults** — trunk `main`, no CI command — and nothing is created until a `set-*` command writes one, so single-player needs no setup.

`set-ci-command` and `set-default-branch` are the writers: they read-modify-write `.forgectl.yaml` atomically (staging file, `fsync`, rename), re-render the whole struct — so comments and hand-chosen key order are **not** preserved — and clear the deprecated `ci_command`/`default_branch` copies still sitting in the plan store's `plan.yaml`. Those two keys are now the lowest layer above the built-in default: readable so pre-split stores keep answering, written by nothing.

## CLI Modes

### Single-shot mode

```sh
forgectl [--db <path>] <command> [args...]
```

Loads the DB, executes one command, saves if mutated, exits. Suitable for scripting and one-off queries.

### Interactive shell mode

```sh
forgectl [--db <path>] shell
```

Loads the DB on startup, then presents a REPL. Each line is parsed as a command. The DB is saved after every mutating command. Type `help` for available commands, `exit` or `quit` to quit. The `help` listing is derived from the same clap parser the prompt feeds every line to, so it is the command surface rather than a description of it; optional arguments collapse into `[opts]`, and `<command> --help` expands them.

Every subcommand works at the prompt, including the three the command line answers before the plan store is loaded — `show-capabilities`, `import` and `shell`. Two of those behave slightly differently there, and say so on the line: `shell` refuses to nest a session inside a session, and `import` with no file refuses because it would otherwise read the export from stdin, which in a session is the command stream. `import <path>` runs, and reloads the session's copy of the plan so the next save cannot write the pre-import plan back over the restored one.

A command that fails at the prompt reports on its own line and the session goes on. That is a property of the dispatch rather than of each command: every arm hands back an outcome instead of exiting, so a failure costs the line and not the session — `set-ci-command` outside a git working tree used to exit 1 from inside the arm, which ended the session and dropped whatever it had not saved yet.

### Exit codes

Both binaries are driven by other programs far more often than by a human — `workctl` shells out to `forgectl` across six subprocess boundaries, the supervisor restarts a loop on what it thinks it sees, and the plugin's command files and hooks branch on what they get back. For all of them the exit status *is* the report; nobody parses prose. The table is defined once, in `forge_core::exit`, so `forgectl` and `workctl` cannot come to mean different things by a number.

| Code | Meaning |
|---|---|
| `0` | The command did what it was asked, **or** answered the question it was asked — including when the answer is "no". |
| `1` | The operation was attempted and failed unexpectedly: git refused, a subprocess died, a file would not open. Also `check-clean`/`tree-status` on a dirty trunk, and `backup` when the push did not land. |
| `2` | The tool could not start: unparseable arguments, `FORGECTL_CAPS`, or configuration. Nothing was read and nothing was written. |
| `3` | The caller does not hold the capability the command needs. Checked before the store is touched. |
| `4` | The work happened in memory and the store **refused** the write. Running the same command again is the fix. |
| `5` | The work happened in memory and the write **failed**. Running it again will not help. |
| `6` | The command started, checked, and **correctly refused**. A precondition was not met and nothing was done. |
| `128` | The question does not apply here: no plan store, or not a git repository. |

Three lines separate the codes that are easy to confuse:

- **Refused (6) versus failed (1).** 6 says the tool is fine, the world is fine, and the answer is no: the feature is not merge-ready, the id is not in the plan, the trunk has uncommitted work. 1 says something went wrong that neither the tool nor the caller predicted. Scripts want the split because 6 is a normal branch in a workflow and 1 is an incident.
- **Refused (6) versus could-not-start (2, 3).** 2 and 3 fire before the command runs, so they say nothing about the plan. 6 is a verdict about the plan. An argument the *command* validates rather than clap — `archive-status --month bogus`, a risk outside 1-10, an unknown `--completion` — is 6 for the same reason: the process started and the store loaded, and then the command looked at what it was handed and said no.
- **Refused (6) versus a negative answer (0).** A command whose job is to *do* something exits non-zero when it did not do it — `merge-feature`, `capture`, `ensure-worktree`, `set-*`, `bump`. A command whose job is to *answer* something exits 0 when it answered, however unwelcome the answer — `check-merge-ready`, `check-group-complete`, `validate-feature`, `audit-*`, `show-*`, `list-*`. Naming an entity the plan does not contain is the one case where an inspection command still refuses, because then it did not answer: there was nothing to look at.

Two deliberate asymmetries, both long-standing:

- A push that fails **after** the work already landed locally is exit 0 for the command that landed it: `merge-feature` (the merge happened, and it has to stay happened regardless of network state) and `capture --push` (the commit is on the branch either way). It is exit 1 for `backup`, whose entire job is the push. `forgectl backup` is the retry for all three.
- `check-clean` and `tree-status` predate this table and keep the numbers their callers already match on (1 for a dirty trunk, 128 for "not forge-managed"). `plugins/common/scripts/trunk-clean-check.sh` matches 1 exactly and blocks the session on it. Both answer 128 for all three states in which the question does not apply — not a git repository, a linked worktree, or a HEAD that is not on the trunk — because "clean" and "never looked" are the two answers a caller must never confuse. `check-clean` used to print `<trunk> is clean.` and exit 0 for every one of them.

**A refusal is not a crash, and a supervisor must not treat it as one.** `forge-supervisor` restarts a vendor that failed, with exponential backoff, up to `--max-restarts`. Restarting a vendor that *refused* spends that budget on a condition re-running cannot change, and then reports it as "Forge failed N times in a row" — so 6 ends the supervision instead, and `workctl run` hands the code straight back. The loop that is meant to outlive the condition is the vendor's own: `forgectl auto-loop --max 0` — the supervisor's default argv, and the daemon shape — keeps ticking through a refusal rather than exiting on it, because a trunk somebody cleans a minute from now is exactly what the next tick should pick up. A *bounded* `auto-loop --max N` stops and reports: it was asked for N ticks and a refusal means there is nothing left for them to do.

**`sync-all` and `sync-all-features` report a gate that could not run**, the way their single-gate siblings (`sync-branch`, `run-ci`, `sync-review`) always have. A gate that *ran* and said no — CI red, a review fail, a branch that does not exist yet — is exit 0: that is the answer, and it is now on the feature. The difference is load-bearing rather than tidy: `workctl`'s loop shells out to `sync-all` and refuses to merge a feature whose refresh did not happen, since `check-merge-ready` would otherwise be answering from state the harness already knows is stale.

Anything a command changed is saved **before** the process reports a failure, never instead of it: an operation can both fail and leave work worth keeping, and losing that work is the worse of the two outcomes. `forgectl shell` is the exception to reporting at all — a refusal inside the session is printed on the line that caused it, and the session's own exit code answers one question only, "is anything still in memory that never reached the disk?"

## Commands

### Capabilities

Commands that **re-wire the plan** are gated behind a capability the caller has to present. The motivating case is an agent handed one feature to implement: it needs to specify and record work, but it must not be able to quietly reorder the DAG it was handed a slice of. "The agent reprioritized the project" is both plausible and very hard to spot after the fact, so the commands that could do it are opt-in.

Capabilities come from the `FORGECTL_CAPS` environment variable, comma- or space-separated, case-insensitive; `all` grants everything.

| Capability | Gates |
|---|---|
| `spec` | `set-criteria`, `set-test-plan`, `set-handoff`, `set-problem`, `set-risk`, `set-kind`, `set-touchpoints`, `set-test-surfaces`, `set-spec-quality` |
| `plan` | `add-feature`, `add-group`, `group-add-feature`, `group-add-child`, `adhoc-start`, `capture`, `set-group-serialization-reason` |
| `replan` | `add-dependency`, `remove-dependency`, `group-remove-feature`, `group-remove-child`, `set-group-depends`, `remove-group-depends`, `set-parallel-safe`, `set-parallel-group`, `set-group-parallel`, `set-group-scout-feature`, `add-parallel-group`, `remove-parallel-group`, `bump`, `bump-now`, `clear-bump-now`, `reopen`, `adhoc-integrate`, `remove-feature` |
| `gate` | `set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import` |

The four lists above are transcribed; `show-capabilities` and `show-plan`'s footer generate them from the gate's own declaration, so those are the ones to trust when this table falls behind. The boundary worth naming explicitly, because hand-written prose has repeatedly got it wrong: putting work *into* a group (`group-add-feature`, `group-add-child`) is `plan` and granted by default; taking it back out is `replan` and is not.

Three states, deliberately distinct:

- **Unset** — the default grant, `spec` + `plan`. Ordinary work needs no setup; reorganization and gate declarations are withheld.
- **Set and non-empty** — exactly what it lists, replacing the default rather than adding to it.
- **Set and empty** (`FORGECTL_CAPS=`) — nothing granted. The read-only posture, and the reason empty isn't folded into unset.

An unknown token is an error (exit 2), not a silent partial grant: `FORGECTL_CAPS=re-plan` failing loudly beats it quietly granting nothing and refusing everything downstream for a reason nobody can see. A refusal exits 3 and names the command, the required capability, what the caller currently holds, and the `FORGECTL_CAPS` value that would fix it — preserving the existing grants rather than telling the caller to overwrite them with the one missing capability.

The gate runs in `run()` **before the database is loaded**, so a refused command cannot create or touch `.forgectl.db`. The interactive shell inherits the process's capabilities and checks every dispatched line, so entering the shell is not a way around the gate.

Never gated: every read-only query, and everything that records what git or CI actually did without also declaring a verdict on it (`sync-*`, `set-branch`, `tick`, `remediate`). Those describe reality rather than reshaping the plan, and gating them would only push agents into editing the database by hand.

`set-ci`, `set-review`, `merge-feature`, `set-default-branch` and `import` moved out of that ungated set in `gate-sha-binding`: a gate verdict is mutable, hand-settable state, and stamping one — or merging on the strength of one, or moving what a verdict is even about, or replacing the whole store `import --force` can — is a stronger claim than recording what git/CI did. They now need the `gate` capability, not granted by default, listed in the table above.

`FORGECTL_AGENT`, if set, names the caller in refusal messages. It grants nothing — it is a label for the log, not an identity check.

`show-capabilities` reports the caller's grants and what each one unlocks. Like the gate itself it runs before the database load, so it still answers in a repo whose database is missing or unreadable.

**This is a guardrail, not a security boundary.** Any caller that can set its own environment can grant itself `replan`. What the mechanism buys is that doing so becomes an explicit, greppable act instead of an accident — the same reasoning as `git push --force-with-lease` over a server-side hook. A real boundary would need the OS-level confinement described under [Sandboxing](#sandboxing), not an environment variable.

### Feature commands

| Command | Mutates | Description |
|---|---|---|
| `add-feature <id> <problem> <branch> [opts]` | yes | Create a feature (risk 1-10, validated; the problem statement may not be blank) |
| `set-status <id> wontfix` | yes | Mark a feature out of scope (the only status this still accepts — every other status is derived, see [Status lifecycle](#status-lifecycle)). A verdict on real work, not a delete — for a record that should never have existed, see `remove-feature` |
| `remove-feature <id>` | yes | Delete a feature's record outright — one commit, whose subject is the invocation, so `git -C <store> log` says what went and `git revert` puts it back. Refused while another feature depends on the id, or a group lists it as a child, names it as its scout feature, or has it in a parallel group — the refusal names the holder. There is no `--force`, because the selectors (`feature_deps_closed`, `group_complete`) read a deleted id as work that has not finished: the dependent never becomes ready, the group never completes, and neither stall says why. `validate-feature` *does* name a dangling dependency, but only for the one record you ask it about. Works on an archived record too. Needs `replan`: taking work out of the ledger is a re-plan, not a spec edit |
| `reopen <id>` | yes | Take a `wontfix` feature back out of the archive and into the active set, at `proposed` (`merged` is refused — merged-ness is read back from git, so it would not stick). Needs `replan`: `set-status` can only ever remove work from the selectable set, and this is its inverse |
| `set-branch <id> --sha <sha>` | yes | Link a feature branch (sets `draft` to false) |
| `set-ci <id> [--green] [--collected N] [--executed N]` | yes | Update CI state (all args optional, omit keeps current). Needs `gate`: a green stamp is a claim, not a record of git/CI reality on its own |
| `set-review <id> <verdict>` | yes | Record review gate result. Needs `gate`, for the same reason `set-ci` does |
| `add-dependency <feature> --depends-on <dep>` | yes | Declare feature dependency (rejects cycles) |
| `remove-dependency <feature> --depends-on <dep>` | yes | Remove a feature dependency |
| `set-parallel-safe <id> --safe <true\|false>` | yes | Set parallel_safe flag (default: false) |
| `set-parallel-group <id> --group <name\|none>` | yes | Set parallel group membership |
| `set-kind <id> <feature\|dev-scout\|chore>` | yes | Change feature kind |
| `set-risk <id> <1-10>` | yes | Set risk level |
| `set-handoff <id> <text>` | yes | Update agent handoff text |
| `set-problem <id> <text>` | yes | Rewrite the problem statement (rejects an empty one) |
| `set-spec-quality <id> <quality\|none>` | yes | Set spec quality rating |
| `set-touchpoints <id> <t1,t2,...>` | yes | Set expected touchpoints |
| `set-test-surfaces <id> <s1,s2,...>` | yes | Set test surfaces |
| `list-features` | no | List all features with status |
| `show-feature <id>` | no | Show full feature details |

### Priority management

| Command | Mutates | Description |
|---|---|---|
| `bump <id>` | yes | Move feature to earliest group where deps are closed |
| `bump-now <id>` | yes | Mark feature for immediate parallel execution (bypasses group ordering) |
| `clear-bump-now <id>` | yes | Clear the `bumped_now` flag |

### Adhoc work

| Command | Mutates | Description |
|---|---|---|
| `adhoc-start <id> --branch <branch>` | yes | Create adhoc feature (no group, minimal metadata, for exploration) |
| `adhoc-status` | no | List all adhoc features |
| `adhoc-integrate <id> --group <group>` | yes | Assign adhoc feature to a group after exploration |

### Group commands

What used to be separate `phase-*`/`release-*` command trees is one `group-*` tree — a "phase" is just a group whose children are features, a "release" is just a group whose children are groups (see [Generic grouping](#generic-grouping)).

| Command | Mutates | Description |
|---|---|---|
| `add-group <id> --name <name> --goal <goal> [--completion all\|any] [--n-of-m N]` | yes | Create a group (`--completion` default `all`; `--n-of-m` overrides to `NOfM(N)`) |
| `group-add-feature <group> <feature>` | yes | Add feature to group |
| `group-remove-feature <group> <feature>` | yes | Remove feature from group |
| `group-add-child <parent> <child>` | yes | Nest one group inside another (rejects direct self-containment) |
| `group-remove-child <parent> <child>` | yes | Un-nest a child group |
| `set-group-depends <group> --depends-on <dep>` | yes | Declare group dependency |
| `remove-group-depends <group> --depends-on <dep>` | yes | Remove a group dependency |
| `set-group-parallel <group> --parallel <true\|false>` | yes | Toggle group parallelizability |
| `set-group-serialization-reason <group> <reason\|none>` | yes | Set why group is serialized |
| `set-group-scout-feature <group> <feature\|none>` | yes | Set scout feature for group |
| `add-parallel-group <group> <group-name> <feature-ids>` | yes | Add a parallel group |
| `remove-parallel-group <group> <group-name>` | yes | Remove a parallel group |
| `list-groups` | no | List groups, status, and child counts |
| `show-group <id>` | no | Show group with children, dependency info, and derived parents |

### Query commands

| Command | Mutates | Description |
|---|---|---|
| `show-ready` | no | Show features ready to develop (deps closed, group unblocked, not claimed by someone else) |
| `show-waterfall` | no | Show root groups in topological order, recursing into children, with feature readiness |
| `check-merge-ready <id>` | no | Evaluate if a feature is mergeable (all gate checks) |
| `check-group-complete <id>` | no | Check if a group is done per its `CompletionRule` |
| `archive-status [--month YYYY-MM] [--json]` | no | Report what is archived per completion month, and how much is still active; `--month` lists one month by id |
| `export` | no | Dump full DB as `{"schema_version", "db"}` JSON to stdout; done features carry completion time, outcome, provenance and resolution |
| `import [file] [--force]` | yes | Restore a database from `export`'s JSON (stdin if no file given); refuses to overwrite an existing file without `--force`. Needs `gate`: `--force` replaces every feature and group the store holds, the strongest rewrite forgectl offers |
| `show-capabilities` | no | Report the caller's `FORGECTL_CAPS` grants and what each unlocks |
| `node init` | writes a file, not the plan | Generate this node's Ed25519 key if it has none, and print the identity; idempotent |
| `node show` | no | Print this node's id, fingerprint, label, public key, and this process's agent id |
| `shell` | n/a | Enter interactive mode |

### Worktree lifecycle

| Command | Mutates | Description |
|---|---|---|
| `ensure-worktree <id>` | yes | Create worktree + branch from main if not exists |
| `find-worktree <id>` | no | Show worktree path for a feature |
| `cleanup-worktrees` | yes | Remove worktrees for merged/wontfix features |
| `worktree-status` | no | Show dirty/detached status for all feature worktrees, each with its feature's claim state |

### Selection

Selection and [merge readiness](#merge-readiness-checks) are the two halves of one queue — see [The DAG is a merge queue, extended backwards](#the-dag-is-a-merge-queue-extended-backwards) for how the pieces map onto a conventional merge queue.

| Command | Mutates | Description |
|---|---|---|
| `select-next [--allow-dirty] [--claim]` | with `--claim` | Pick the best feature (bumped first, then plan-order, deps-closed), excluding anything claimed by someone else |
| `select-batch [--max-spec N] [--allow-dirty] [--claim]` | with `--claim` | Pick primary + N speculative features (parallel_safe, cross-group); `--claim` claims only the primary |
| `lease-batch [--capacity N] [--allow-dirty] [--json]` | yes, unless nothing was owned and nothing was claimed | Atomically reconcile the caller's existing claims, renew whatever leases it still owns, select a `select-batch`-equivalent wave, and claim every feature the wave returns (primary and speculative alike); `--json` reports assignments/merge-ready/renewed/blockers and one overall outcome (`dispatch`/`merge-ready`/`wait`/`needs-operator`), the last two carrying retry timing where a live claim explains the wait |
| `claim <id>` | yes | Claim the feature named, rather than the one the selectors would pick; refuses a live claim held by anyone else |
| `release-claim <id> [--force]` | yes | Give up a claim without merging or waiting out the lease; `--force` is needed for any live claim whose agent id is not the caller's, which for an unnamed caller includes its own |
| `plan-position <id>` | no | Show where a feature sits in the execution queue |
| `status-summary` | no | Dashboard: counts by status, group completion, uncommitted trunk paths |
| `check-clean` | no | List uncommitted trunk paths and who claims them; exits non-zero when dirty |

Plan order is `group_index * 10 + risk`, where `group_index` is the position of the feature's group in the sorted list of leaf group ids — so **group ids are load-bearing**: renaming a group reorders the queue. A feature in no group sorts after every grouped one.

`--claim` is how a caller actually takes a feature: it stamps `claimed_by`/`claimed_at` and, if the feature hasn't started yet, advances it to `in-progress` — see [Claims and leases](#claims-and-leases). Without `--claim`, selection stays a pure read, as before.

`bump-now` jumps the queue: `select_next` and `select_batch` both consult one `bumped_ready` predicate, which still requires closed dependencies and still applies spin detection. A bump reorders work; it does not make ineligible work eligible.

### Trunk hygiene

Work is supposed to reach trunk through a feature branch, never by accumulating in trunk's working tree. Two commands enforce that mechanically:

| Command | Mutates | Description |
|---|---|---|
| `capture <id> [-m msg] [--push] [--dry-run] [-- <paths>]` | yes | Commit trunk's working tree onto a new branch, register it as an adhoc feature, leave trunk clean |
| `check-clean` | no | Report uncommitted trunk paths, attributed to the features whose touchpoints cover them |

`select-next`, `select-batch`, `ensure-worktree`, `tick` and `auto-loop` refuse to hand out work while trunk is dirty, naming `capture` as the way out; `--allow-dirty` overrides. The refusal goes to **stderr** and exits 6, like every other refusal that carries a status: `workctl` builds its account of a failed forge subprocess out of stderr, and with the refusal on stdout the only thing there was the version banner — which duly became the harness's explanation of why `ensure-worktree` failed. The guard fires only in the main checkout with HEAD on the configured trunk — a dirty *feature* worktree is work in progress, not a problem.

`capture` runs `git add`, which makes it the most destructive thing forgectl does, so every refusal path returns before anything is staged or switched: clean tree, HEAD off trunk, linked worktree, in-progress merge/rebase/revert/cherry-pick, existing feature id or branch, or pathspecs matching nothing. Ignored files never reach the commit.

### Merge readiness checks

`check-merge-ready` evaluates these reason codes:

| Reason code | Meaning |
|-------------|---------|
| `already-done` | Status is `merged` or `wontfix` (short-circuits) |
| `branch-has-no-commits` | `draft == true` (branch has no commits of its own yet) |
| `acceptance-criteria-empty` | `acceptance_criteria` is empty |
| `branch-behind` | `branch_behind == true` (feature branch is behind main) |
| `checks-not-green` | `ci_checks_green == false` |
| `tests-did-not-execute` | `ci_tests_executed == 0` (skipped for `proposed` status) |
| `ci-report-missing` | `ci_tests_collected == 0` (unknown test-execution evidence), and only when `ci.require_test_evidence: true` in `.forgectl.yaml` — default `false`, so this never fires unconfigured (`ci-zero-tests-blocks-merge`) |
| `ci-stale` | `ci_head_sha != branch_sha` (only once CI has run at least once) |
| `review-fail` | `review_verdict` is not `pass` or `advisory` |
| `review-stale` | `review_head_sha != branch_sha` |
| `no-branch` | `branch_sha` is None |
| `branch-not-mergeable` | `mergeable == false` (only when branch is linked) |

## Flow control

`forge-flow` provides YAML-based control flow for stochastic/inference steps. The user defines a flow as YAML; `workctl` handles routing between steps; the inference agent simply responds to prompts. These commands live in `workctl`, not `forgectl`.

A skill is just a flow, referenced by convention — see [Skills are flows](#skills-are-flows) below. There is no separate skill type, table, or command tree.

### Flow commands

| Command | Mutates | Description |
|---|---|---|
| `workctl flow register <id> --file <yaml>` | yes | Register a flow from a YAML file, as a new live version |
| `workctl flow list` | no | List all registered flows |
| `workctl flow show <id>` | no | Show a flow definition |
| `workctl flow prompt <id> [--vendor <v>]` | no | Print the current prompt for an execution; `@skill:` references are resolved (run to completion) only if `--vendor` is given |
| `workctl flow start <id> [--vendor <v>] [start flags]` | yes | Start or resume a flow execution, prints first prompt |
| `workctl flow advance <id> --response <resp> [--vendor <v>]` | yes | Feed agent response, evaluate conditions, route to next step |
| `workctl flow auto <id> --vendor <v> [start flags]` | yes | Run a flow end to end automatically — see [Running a flow autonomously](#running-a-flow-autonomously) |
| `workctl flow feedback <execution-id> --outcome ok\|bad [--note] [--by]` | yes | Record a human verdict on whether an execution succeeded — see [Human feedback](#human-feedback) |
| `workctl flow versions <id>` | no | List a flow's versions (status, origin, note) — see [Versioning](#versioning) |
| `workctl flow approve <id> --version <n>` | yes | Promote a pending draft version to live |
| `workctl flow rollback <id> --version <n>` | yes | Reactivate a previously-live version |

**Why `flow prompt`/`start`/`advance` only resolve `@skill:` references when `--vendor` is given.** Resolving a reference now means *running* the referenced flow to completion (see [Nested flow execution](#nested-flow-execution) below), not splicing in static text — that spends real time and, potentially, real money. These manual, single-step commands leave references as literal, unresolved `@skill:<id>` tokens unless a vendor is explicitly supplied to actually run them.

"start flags" are the governance/rewrite flags shared by `flow start` and `flow auto` — `--budget-tokens`/`--budget-usd`, `--spin-check-vendor`/`--spin-check-every`, `--apply-to`/`--apply-var`/`--draft` — covered in [Governance](#governance) and [Agent-driven rewriting](#agent-driven-rewriting---apply-to).

### Flow YAML schema

```yaml
name: feature-intake
steps:
  - id: classify
    prompt: "Classify. Reply with JSON: {\"novel\": true, \"existing_feature\": null}"
    expect: json
    branches:
      - condition: .novel == true && .existing_feature == null
        goto: deep-research
    default: quick-triage
    output: classification

  - id: deep-research
    prompt: "Research deeply."
    expect: text
    goto: create-feature

  - id: quick-triage
    prompt: "Quick triage."
    expect: text
    output: summary

  - id: cleanup
    prompt: "Tidy up."
    expect: text
    if: always()
```

`if:` on a step is a condition over the previous step's outcome. False means the
step is **recorded as `skipped` and never run** — recorded rather than omitted,
so "the guard was false" and "nothing happened" stay distinguishable
afterwards — and the execution moves to the step's `default:`, or failing that
the step written after it. It is checked at `flow register` time like a branch
condition, and for a sharper reason: an unreadable branch condition falls
through to `default:`, while an unreadable `if:` evaluates false and removes the
step from the flow.

### Step results

Each entry in an execution's `executed[]` carries the two-level result model,
which is GitHub's, deliberately — the contract is well understood and agents
already know it:

- `status` — `queued`, `in_progress`, `completed`
- `conclusion` — `success`, `failure`, `cancelled`, `skipped`, `timed_out`,
  `halted`

`halted` carries the existing `HaltReason`, so budget exhaustion and
judged-stalled stay distinguishable. Each entry also records `started_at`,
`finished_at` and the `node` that ran it; a step's start is the finish of the
step before it, and the first step of an execution has none, because nothing
observed it. `Database::flow_advance_on` is the surface that records the clock
and the node — `flow_advance` is it with neither, for callers that have neither
to give.

This record is what generalises `ci_checks_green`: `check-merge-ready` can ask
whether every *required* step at this SHA concluded `success`, where a missing
result and a result against another commit both count as not successful. Today a
feature carries exactly one implicit check and the gate reads it from
`ci_checks_green`/`ci_head_sha`; the general predicate lives beside it in
`forge_core::required_steps_not_successful`, with a test that it returns the same
verdicts on the same inputs.

### Condition language

Evaluated on the previous step's **outcome**, not on its raw reply. A prompt
step's outcome is the parsed JSON reply when `expect: json` — which is why every
`.field` condition means exactly what it always did — and `{"text": "…"}` when
`expect: text`, which is what makes a text step routable by anything other than
`default:`. Every step kind produces an outcome, so the same conditions route a
`run` step or a nested flow when those arrive.
- `.field == value` — equality (`true`, `false`, `null`, string, number)
- `.field != value` — inequality
- `!cond` — negation, where `cond` is itself a comparison or a `(group)`
- `cond1 && cond2` — both true
- `cond1 || cond2` — either true
- `(cond)` — grouping
- `success()`, `failure()`, `always()` — the upstream outcome's **conclusion**,
  rather than any field of its value. `always()` is the cleanup idiom and
  `failure()` the triage one. They are terms like a comparison, so
  `failure() && .retryable == true` and `!success()` mean what they look like.
- `default:` — fallback when no branch matches

**Precedence is the ordinary one**: `||` binds loosest, then `&&`, then a
leading `!`, and a comparison binds tightest. So `.a == 1 && .b == 2 || .c == 3`
means `(.a && .b) || .c`, and parentheses are how you say the other thing.

`!` negates the whole comparison to its right — `!.ok == true` is
`!(.ok == true)`, not C's `(!.ok) == true`, which is not expressible here
because the left side of `==` is a path into the response rather than a boolean.

A comparison's expected value is bare, unquoted text, so it may contain spaces
and `=` (`.status == in progress`, `.expr == a=b`) but **not** `&&`, `||` or a
leading `!` — those are operators wherever they appear outside parentheses.

**There is no truthiness.** A bare path is not a condition: `.ok` does not mean
"`.ok` is present and truthy", because that would mean this language deciding
what `0`, `""` and `[]` are worth in somebody else's JSON. Write `.ok == true`.
Negation follows from that: `! .field` is not a condition either, since there is
no bare path for it to negate — write `!(.field == true)` or `.field != true`.

`flow register` refuses a bare path and a `!` on one, with the reason, along
with a condition whose parentheses do not balance and one whose grouping puts a
parenthesis on the left of a comparison (`(.a == 1) == 2`). Each of those is a
condition no reader can assign a meaning to, and the refusal happens at
registration because that is the last moment a human is still watching. A flow
registered before the check takes its `default:`, and note that one unreadable
operand is enough: an unreadable fragment poisons the whole condition rather than
counting as locally false, so `.a == 1 || .ok` matches nothing even when `.a`
is `1`. Half-working is how a mistyped branch sits in a flow for months
looking correct.

### Skills are flows

A skill used to be a separate type: an inert prompt fragment, stored in its own DB table, spliced verbatim into a flow step's prompt wherever `@skill:<id>` appeared. That distinction is gone. **A skill is just a flow, referenced by convention** — any registered flow can be pointed at with `@skill:<id>` from another flow's step. There is no separate `RegisteredSkill` type, no `skills` table, and no `workctl skill` command tree; `workctl flow register`/`list`/`show` is the only registration surface.

The consequence that makes this more than a rename: referencing a flow now means *running* it, and running means spawning a vendor (I/O). `forge-core` is deliberately zero-I/O (see [Overview](#overview)), so this can't be the pure DB-layer string substitution the old skill injection was — it's a real recursive execution engine, living in `workctl` (`flow_engine.rs`), not `forge-core`. See [Nested flow execution](#nested-flow-execution) below.

A `RegisteredFlow` gained `description`/`tags` (migrated from the old skill type, for discoverability) and an optional `vendor` field — a flow can name its own default vendor for when it's nest-run as a reference, overriding whatever vendor the referencing execution is using. Left unset, it inherits the caller's vendor.

### Nested flow execution

When a step's prompt contains `@skill:<id>`, `workctl` starts a fresh execution of flow `<id>`, drives it to completion (its own steps, its own branching, its own vendor calls), and splices its final output into the parent prompt at that position — the last executed step's `output` variable if it named one, otherwise its raw response. This is recursive: the nested flow's own steps go through the same resolution, so `A` referencing `B` referencing `A` is not a special case, just execution.

**Self-reference and cycles are allowed on purpose.** There is no cycle detection and no depth limit as a product feature — an intentionally repeating flow (a loop that runs until some condition inside it says stop) is a supported shape, not a bug to guard against. What actually bounds such a flow is a budget, not structure — see [Governance](#governance) below.

One narrow exception exists for stack safety, not as a cycle limit: resolving `@skill:` references happens on the Rust call stack, and a flow whose entire prompt is just a reference to itself can recurse without ever completing a vendor call — meaning no spend ever accumulates for the budget check to catch, before the process stack-overflows. A hard-coded depth valve (`MAX_RESOLVE_DEPTH = 200` in `flow_engine.rs`), far above any legitimate nesting, catches only this specific degenerate case. A flow that loops via its own branches within one execution — the realistic "loop that doesn't end" — is untouched by this and governed entirely by budget.

A nested execution that ends **halted** (budget exhausted or judged stalled — see [Governance](#governance)) is not treated as a successful reference: its half-finished output is never spliced into the parent prompt. The whole containing run aborts instead, the same way a vendor error already aborts `flow auto` today.

### Governance

Two independent mechanisms bound a flow execution and everything it nest-runs — one hard, one soft.

**Budget — the hard backstop.** Set once, on `flow start`/`flow auto`, with `--budget-tokens <n>` and/or `--budget-usd <f>`. Persisted on the *root* execution; every nested execution it triggers via `@skill:` shares that same wallet rather than getting its own, so a deeply nested loop can't dodge its parent's ceiling. Checked before every vendor call (`Database::flow_check_budget`); once exceeded, the execution halts with `BudgetExhausted` rather than making another call. Spend accumulates (`flow_record_spend`) after any vendor call that reports usage, via a vendor's optional `usage_tokens_field`/`usage_cost_field` (extracted from JSON output the same way `error_field` already is — see [Agent vendors](#agent-vendors)), set with `--usage-tokens-field`/`--usage-cost-field` on `vendor register`. The `claude` preset sets `usage_cost_field` to `total_cost_usd` automatically, since that CLI's `-p --output-format json` envelope exposes it at the top level; `codex`/`opencode` don't report a top-level cost or token count today, so budgets against those vendors need a manually registered field or stay enforced on wall-clock/step limits alone.

**Spin-check — a soft, model-judged signal.** Set with `--spin-check-vendor <id>` (and optionally `--spin-check-every <n>`, default 5). Every `n` steps, the named vendor is asked to judge a transcript of the execution's last few steps — *"is this making progress, or stuck/repeating without progress?"* — and the execution halts with `JudgedStalled` if the answer is no. This deliberately reuses the ordinary vendor mechanism rather than being bespoke ML plumbing: the judge can be an LLM, a cheap classifier, or any other registered vendor — swapping one in is a registration, not a code change. A broken or unreachable judge logs a warning and the run continues; a spin-check must not be able to kill otherwise-healthy work. Unlike budget, spin-check is per-execution, not root-scoped: a nested loop that's genuinely stuck is a fact about that loop, judged on its own transcript, whether or not the outer flow is fine.

### Human feedback

`workctl flow feedback <execution-id> --outcome ok|bad [--note "..."] [--by "..."]` records a human's verdict on whether that execution succeeded — one current verdict per execution (recording again overwrites it; it's not an append-only log), and not gated on the execution having finished, since a human watching the real world can flag a stalled or still-running execution too. `workctl flow feedback` is deliberately out-of-band from `flow auto`/`work`/`loop`, which stay fully unattended — a human reviews at their own pace, separately, rather than the loop pausing for one.

`flow_feedback_for(flow_id)` — used when assembling a rewrite prompt, see below — returns every execution of that flow with recorded feedback, oldest first.

### Versioning

A `RegisteredFlow` keeps its full edit history as `versions: Vec<FlowVersion>`, each tagged `Live`, `Pending`, or `Superseded`. Exactly one version is `Live` at a time; that's the only one `flow_start`/`flow_current_prompt`/`flow_advance` and nested `@skill:` resolution ever see. A `Pending` version — a draft, not yet approved — never touches the flow's live content; this is what makes "a draft can never be served" true by construction rather than by an added check.

`flow approve`/`flow rollback` (table above) both flip status on the existing version entry in place — they don't create a new version number or duplicate content. `approve` requires the target be `Pending`; `rollback` requires `Live` or `Superseded` (rejecting `Pending`, pointing at `approve` instead) and treats "already live" as a harmless no-op.

Every version records its `origin`: `Human` (registered/edited directly) or `Rewrite { vendor_id }` (proposed by an agent — see below).

### Agent-driven rewriting: `--apply-to`

There is no separate "rewrite" command. `--apply-to <flow-id>` (plus `--apply-var <name>`, default `revised_yaml`, and `--draft`) on `flow start`/`flow auto` is what turns "run a flow" into "run a flow as a proposed rewrite of another flow" — the entire feature is those three flags plus the versioning and feedback machinery above, not bespoke code.

When such a run finishes cleanly (not halted), `workctl` reads the named output variable, validates it with `forge_flow::parse_flow_yaml` (in `workctl`, not `forge-core` — see [Dependencies](#dependencies) below), and on success calls `flow_apply_version` on the target: `Live` by default, `Pending` if `--draft` was passed. A parse failure aborts with nothing written, the same contract `flow register` already has.

Whenever `--apply-to` is set, `{{target.id}}`, `{{target.raw_yaml}}`, and `{{target.feedback}}` (a rendered bullet list of that flow's recorded feedback, or `(none)`) are available in every prompt this execution builds — the rewrite-only counterpart of `{{feature.*}}` in `workctl work` (see below). An unbound `{{target.*}}` reference is a hard error before the agent is spawned, the same rule feature placeholders already follow.

`flows/meta-improve.yaml` is a shipped reference flow — a minimal, single-step illustration of the pattern (the same "reference, not the thing you run as-is" status as `docker/agent.Dockerfile`):

```
workctl flow register meta-improve --file flows/meta-improve.yaml
workctl flow auto meta-improve --vendor claude --apply-to my-flow --apply-var revised_yaml [--draft]
```

### Architecture

```
YAML file → parse_flow_yaml → Flow { steps[] }
                    ↓
        flow_start / flow_current_prompt
                    ↓
   flow_engine::resolve_flow_references (nested @skill: runs)
                    ↓
              build_prompt() → agent
                    ↓
              flow_advance(response) → evaluate conditions → route
```

`workctl` is the control plane — it evaluates conditions and routes between steps. The inference agent is the data plane — it just replies to each prompt. (`crates/flow::FlowExecutor` implements the same step/prompt/advance cycle as a standalone type, but nothing in `forgectl` or `workctl` currently drives it — the production path is `forge_core::Database`'s `flow_*` methods plus `workctl`'s `flow_engine`, described above.)

## Dependencies

### Workspace crates

| Crate | Internal deps |
|---|---|
| `forge-core` | none |
| `forge-git` | `forge-core`, `serde_json` |
| `forge-ci` | `forge-core`, `forge-git`, `forge-flow`, `forge-sandbox`, `serde`, `serde_json` |
| `forge-workflow` | `forge-core`, `forge-git`, `forge-ci` |
| `forge-flow` | `forge-core`, `serde_yaml` |
| `forge-supervisor` | `serde`, `serde_yaml` |
| `forge-agent` | `forge-core`, `serde_json` |
| `forgectl` | `forge-core`, `forge-git`, `forge-ci`, `forge-workflow` (and `forge-flow` transitively, through `forge-ci`) |
| `workctl` | `forge-core`, `forge-flow`, `forge-ci`, `forge-supervisor`, `forge-agent`, `serde_json` |

### External crates

| Crate | Used by | Purpose |
|---|---|---|
| clap (4) | `forgectl`, `workctl` | CLI argument parsing, derive-based |
| serde (1) | `forge-core`, `forge-flow`, `forge-supervisor` | Serialization framework |
| bincode (=1.3.3) | `forge-core` | Binary serialization of the database |
| serde_json (1) | `forge-git`, `forge-ci`, `forge-core`, `workctl` | JSON parsing (workctl: parsing a spin-check judge's verdict) |
| serde_yaml (0.9) | `forge-flow`, `forge-supervisor` | YAML parsing for flow definitions |
| shlex (1) | `forgectl` | Shell-style quoting for interactive input |

No third-party C libraries: every crate above is pure Rust, so the binaries link nothing beyond the platform's own — `ldd target/release/forgectl` prints `libc`, `libgcc_s` and the loader, and that is the whole list. They are not static builds and do not claim to be. What they do depend on at run time is programs on `PATH` — `git` throughout, `docker` and (inside the container it starts) `sh -c` for the CI command, and `ssh-keygen` for `forgectl node init` (and for `node show` on a key whose `.pub` is missing). A host with no `docker` on `PATH` is refused by name rather than falling back to running the CI command directly (`ci-runs-unconfined`; `forge_sandbox::refuse_without_docker`). Reading a node key needs no subprocess: `crates/core/src/node.rs` computes the fingerprint itself, which is why it carries its own SHA-256 and base64.

## CI and review

CI is not hardcoded to any language, framework, or tool. The user defines a **shell command** that forgectl executes on the feature's branch. Exit code 0 = green, non-zero = fail. stdout/stderr are captured for reporting.

### How it works

1. User sets the CI command: `forgectl set-ci-command "cargo test"`. That writes `ci.command` into the committed `.forgectl.yaml` at the code repo root — not into the plan store — so a second host cloning the repo runs the same CI without being told (see [Configuration](#configuration)). The edit is left uncommitted for review, like any other change to the working tree.
2. User names an image the command runs in — `ci.image` in the same file (a local image, a remote reference, or `dockerfile:<path>` naming a Dockerfile the harness builds), or nothing at all, in which case `sandbox.image` (the agent's) is used (see [Sandboxing](#sandboxing) and "Why Docker only" below). With neither set, `run-ci`/`ci-exec` refuse by name rather than falling back to the host.
3. `run-ci <feature>` checks out the feature branch, confines `sh -c "<ci_command>"` inside a container built from the resolved image — mounting *only* the worktree, forwarding *no* ambient environment variable that `ci.env` does not name — records the exit code, switches back to main.
4. The CI command can be anything a plain `sh -c` inside that image can run: `cargo test`, `make ci`, a project's own test runner. It cannot itself start containers (see "Docker-in-Docker" below) and it cannot reach a binary, a file, or an environment variable the image and the mount do not already provide.

### Cost accounting

The full profiling contract and its distributed-placement boundary are in
[`technical/ci-cost-accounting.md`](technical/ci-cost-accounting.md).

Every completed CI run appends a self-contained `ci_cost` event to its existing
node-local JSONL log. The event carries the verdict and the configuration key
`(workflow, workflow_hash, step, image)`; it deliberately carries no feature or
sha in that key, so an estimate survives the feature that first produced it,
while a changed workflow definition never gets blended with the old command.
The measurements are nullable: unavailable is JSON `null`, never numeric zero.

The confined executor reads CPU usage and peak memory from the command
container's cgroup at exit. It retains the stopped container just long enough
to read Docker's writable-layer `SizeRw`, removes it, and sums that with the
allocated-byte growth of the bind-mounted worktree. A multi-command step uses
one container per command, so CPU and writable-layer bytes are summed, memory
is the greatest peak, and wall/worktree growth cover the whole step. An
unconfined library caller can still record wall and worktree growth, but its
container-only fields stay unknown.

Raw cgroup CPU microseconds remain in the event as an auditable counter, but
they are not treated as equal work across heterogeneous processors. Average
CPU demand in millicores (`cpu / wall`) is a node-local packing observation.
Cross-machine efficiency uses the exact keyed CI step itself as the reference
workload: successful steps per CPU-hour. Two hosts that have both observed the
same step can therefore be compared without pretending cycles, instructions,
clock frequency, or a synthetic microbenchmark mean the same thing for a
compiler and test suite. A sample is never transferred to an unseen hardware
class as though the destination had measured it.

`forgectl ci cost <step>` scans every retained plain or compressed log, groups
samples by the full configuration key, and reports median, nearest-rank p90,
and the sample count for wall, raw CPU, average CPU demand, successful-step CPU
efficiency, peak memory, worktree disk, container disk, and their disk total.
Unknown values are omitted from that metric's percentile rather than changed
to zero. A step with no retained samples prints `no data` and invents no
default.

**Confinement is real, not an example an operator has to reproduce.** Before `ci-runs-unconfined` that `sh -c` ran on the host and inherited the caller's entire environment — the gap [`technical/universal-isolation.md`](technical/universal-isolation.md), adopted 2026-08-24, rules must close, and which this section now describes as shipped: a gate verdict no longer depends on the shell that invoked it (a `sync-all` carrying `FORGECTL_AGENT` returns the same verdict as one under `env -u`, because the container never receives either), and a CI run cannot reach or modify host state outside the worktree it was given.

### Review

Review is a derived gate — it computes a verdict from stored CI test counts and feature status. No script execution. It evaluates whether tests ran and whether coverage meets a threshold.

### Examples

```sh
# Rust project — .forgectl.yaml
ci:
  command: 'cargo check && cargo clippy && cargo test'
  image: 'rust:1'   # omit to fall back to sandbox.image
```

Docker-in-Docker — a CI script that itself runs `docker`, `docker compose`, or
mounts `/var/run/docker.sock` — is **not supported**. Mounting the host's
docker socket into a confined container hands back everything confinement took
away, so there is no flag or config key that grants it; a `ci_command` that
tries reaches a daemon the container cannot see. See "Docker-in-Docker" below.

## Agent vendors

A **vendor** is a headless agent CLI the harness spawns as a subprocess: give it a prompt, get back text. `workctl` drives Claude Code, Codex, OpenCode, and anything else with a non-interactive mode this way.

Vendors are **user-registered configs, not hardcoded integrations** — the same choice made for the CI command. Supporting a new agent CLI is a registration, not a code change.

### Vendor commands

| Command | Mutates | Description |
|---|---|---|
| `workctl vendor preset` | no | List built-in presets |
| `workctl vendor preset <id> [--as-id <id>]` | yes | Register from a preset |
| `workctl vendor register <id> --binary <b> --args=<a,b,c> [--prompt-via arg\|stdin] [--output text\|json] [--json-field <f>] [--error-field <f>] [--usage-tokens-field <f>] [--usage-cost-field <f>]` | yes | Register manually |
| `workctl vendor list` / `show <id>` | no | Inspect registrations |
| `workctl vendor delete <id>` | yes | Remove a vendor |
| `workctl vendor invoke <id> --prompt <p> [--timeout <s>]` | no | One-off call, to check a registration |

Pass `--args` as `--args=--bare,-p,{prompt}` — the values start with hyphens, so the `=` form is required.

### Prompt delivery and output

| Setting | Meaning |
|---|---|
| `--prompt-via arg` | The literal `{prompt}` in `--args` is replaced with the prompt. Registration is rejected if no placeholder is present. |
| `--prompt-via stdin` | The prompt is written to the process's stdin, which is then closed. |
| `--output text` | Stdout, trimmed, is the reply. |
| `--output json --json-field result` | Stdout is parsed as JSON and this top-level field is the reply. |

Vendors are spawned with `execve` directly, **never through a shell**, so prompt text containing quotes, newlines, `$(...)`, or backticks is inert and needs no escaping.

A non-zero exit is treated as an error rather than a reply — agent CLIs report real failures that way, and feeding a diagnostic back into a flow as if it were model output would corrupt the run. Stdout and stderr are drained on separate threads, so a vendor emitting more than a pipe buffer cannot deadlock the poll loop.

### Built-in presets

| Preset | Command | Confidence |
|---|---|---|
| `claude` | `claude -p --output-format json` (prompt on stdin) → `.result`, error `.is_error` | **Verified** — ran a real flow end to end |
| `opencode` | `opencode run --auto -m opencode/nemotron-3.5-lightning-free` (prompt on stdin) → text | **Verified** — ran a real flow end to end |
| `codex` | `codex exec --skip-git-repo-check` (prompt on stdin) → text | **Partly verified** — see below |

All three ship on `--prompt-via stdin`, not `arg`: argv is visible to any other process on the host through the process table (`ps`, /proc), which a prompt carrying task or repo context should not be. Confirmed directly, not assumed — claude and opencode by a real invocation with the prompt argument omitted and piped on stdin instead, codex the same way its own `--help` documents ("if not provided as an argument, instructions are read from stdin").

Confidence is recorded per preset and shown when listing or installing one:

- **Verified** — run against the real CLI, reply extracted correctly end to end.
- **Partly verified** — subcommand and output plumbing checked, but a successful reply was not observed (e.g. the account was out of credits).
- **Unverified** — best-effort defaults, never run.

**Pin the model.** The `opencode` preset names a model explicitly, and a free one. Leaving it out used whatever the account default happened to be — a default that rotates and has been a paid model, so adopting the preset could bill someone who never chose a model. Free models exist only on the `opencode/` (Zen) provider; nothing under `opencode-go/` is free. The `claude` and `codex` presets are marked as billing your account, since neither has a free tier.

Notes from verifying these against the installed CLIs:

- The `claude` preset deliberately omits `--bare`. It skips hook/plugin/MCP discovery, which is desirable unattended, but requires `ANTHROPIC_API_KEY` and so breaks the common OAuth login. Add it yourself for API-key setups.
- `opencode run` needs `--auto` to approve permissions unattended, or a run can block.
- `codex exec` sends its banner, model info, and logs to **stderr**, leaving stdout as the final message. Failures (including usage limits) exit non-zero, so the exit-code check catches them.
- **Both `codex --json` and `opencode --format json` emit JSONL event streams, not a single object.** Do not point `--output json` at them; use text.

Antigravity has no preset — its headless invocation was not confirmed, and guessing flags would produce a spawn failure rather than a useful default. `vendor register` covers it.

### In-band failures

Some agent CLIs report failure inside their output while still exiting 0. A vendor may declare `--error-field <name>`: if that top-level JSON field is truthy, the run is an error even on a clean exit. The `claude` preset sets it to `is_error`. Without this, an error message would be fed into a flow as though it were a model reply — the failure mode that makes an autonomous loop untrustworthy.

### Usage tracking

`RegisteredVendor` also carries optional `usage_tokens_field`/`usage_cost_field`, set with `--usage-tokens-field <name>`/`--usage-cost-field <name>` on `vendor register` and extracted from JSON output the same way `error_field` is. These feed the budget mechanism in [Governance](#governance). `workctl vendor preset claude` sets `usage_cost_field` automatically; other presets and manually registered vendors need it set explicitly if their CLI reports usage.

### Running a flow autonomously

```
workctl flow auto <flow-id|execution-id> --vendor <id> [--max-steps 25] [--timeout 300] [--verbose]
```

This closes the loop: build the current step's prompt (with `@skill:` references resolved by nest-running them — see [Nested flow execution](#nested-flow-execution)) → spawn the vendor → feed its reply back through `flow_advance` → evaluate branch conditions → repeat until the flow completes or halts.

- The DB is saved **after every step**, so an interrupted run leaves a resumable execution rather than losing progress.
- Passing an execution id instead of a flow id resumes that execution rather than starting a new one.
- `--max-steps` is a runaway guard; hitting it stops the run and prints the resume command.
- A vendor failure, a timeout, or a reply the step cannot use (e.g. prose for an `expect: json` step) stops the run and reports why. The failed step is **not** recorded as executed.

## The forge/harness bridge: `workctl work`

`flow auto` drives an agent, and the forge decides what to work on — `work` joins them.

```
workctl work --vendor <id> --flow <id> [--feature <id>] [--sync] [--dry-run]
```

1. **Select** — asks the forge via `select_next()`, or takes `--feature <id>`.
2. **Bind** — substitutes `{{feature.*}}` placeholders in each step's prompt, so the agent receives the forge's decision as real context.
3. **Run** — drives the flow through the vendor, exactly as `flow auto` does.
4. **Observe** (`--sync`) — shells out to `forgectl sync-all <id>`, then reloads the DB.

### Prompt placeholders

| Placeholder | Value |
|---|---|
| `{{feature.id}}` `{{feature.problem}}` `{{feature.branch}}` | Identity |
| `{{feature.status}}` `{{feature.kind}}` `{{feature.risk}}` | Classification |
| `{{feature.handoff}}` | The agent handoff note |
| `{{feature.criteria}}` `{{feature.test_plan}}` `{{feature.touchpoints}}` `{{feature.test_surfaces}}` `{{feature.dependencies}}` | Rendered as bullet lists; empty ones render `(none)` |

| `{{feature.blockers}}` `{{feature.ci_status}}` `{{feature.ci_output}}` | The forge's current verdict — see below |

An unknown placeholder, or any placeholder with no feature bound, is a **hard error before the agent is spawned**. A literal `{{feature.problem}}` reaching an agent would silently produce nonsense work.

### The feedback loop

The verdict placeholders are what let a retry differ from the first attempt. Without them the loop re-prompts a stalled feature with **byte-identical text**: the agent is asked to do the same thing again, with no indication that its last attempt failed or why, and the stall detector gives up two rounds later having taught it nothing.

`{{feature.blockers}}` renders the current `check_merge_ready` reasons; `{{feature.ci_output}}` renders what the CI command actually printed, which `run_ci` now records on the feature (capped at 4000 characters, since it is persisted and pasted into prompts). The context is rebuilt before every step, so a repair prompt reflects the verdict as it stands now rather than when the run began.

A flow that includes them turns the loop from grinding into converging. Demonstrated with a CI check whose failure message is the *only* place the required filename appears:

| Iteration | What happened |
|---|---|
| 1 | The agent has only a vague handoff, flails, and times out. CI fails: `required file VERIFY_TOKEN_9f3.txt is missing` |
| 2 | That output is now in the prompt. The agent creates the file, commits, and CI passes. |

The agent could not have guessed the name; it came from the feedback.

### Why the agent cannot report its own success

`work` never writes feature status from the agent's reply. The forge derives state from **git and CI** — deterministic checks — so a model asserting "done" cannot move a feature. `--sync` asks the forge to re-observe reality instead.

This is the layering that makes the split worth having: the harness supplies context and drives the agent, and the forge independently verifies the result. It is also why `workctl` shells out to `forgectl` here rather than deriving the answer itself. The harness names no `forge-git` dependency and no `forge-workflow` dependency, and the one thing it links `forge-ci` for is `RunExecutor` — which runs a `run:` step's commands and produces an exit code, judging no feature and reading no git state (see [Dependency direction](#workspace)). Verdicts stay the forge's, so the forge remains the only thing that decides what is true.

Because `forgectl sync-all` rewrites the DB file, `work --sync` reloads it afterwards and does **not** save its own in-memory copy, which would otherwise undo what the forge just wrote.

## The autonomous loop: `workctl loop`

`work` handles one feature. `loop` works the plan until it runs out.

```
workctl loop --vendor <id> --flow <id> [--max-iterations 10] [--worktree] [--max-stalls 2]
```

Each iteration: ask the forge to select → run the agent through the flow → sync so the forge re-observes git and CI → decide whether anything actually moved.

It stops when the forge has nothing ready, the iteration budget is spent, or every remaining feature has stalled.

**Features the forge already considers ready are not re-worked.** Selection scores by group and risk, not by merge readiness, so a finished feature stays selectable — and without a guard the loop pays an agent to redo work that is already done. With `--merge` such features are merged and the loop moves on; without it they are reported once and the loop goes idle rather than spinning on them.

### Parallel dispatch

```
workctl loop --vendor <id> --flow <id> --parallel 3
```

Each iteration takes up to `--parallel` features — the primary from `select_next`, topped up with speculative candidates from `select_batch` — and drives them together.

**Only the agent calls run concurrently.** Prompt building, flow advancement, and saving stay serial: they all touch one `Database`, which is a single file rewritten wholesale, so concurrent writers would clobber each other. Worktree creation is serial too, since `git worktree add` mutates shared repo state.

Features advance in lockstep, one step per round. A fast feature waits for the slowest in each round — some wasted wall clock in exchange for no shared mutable state during the agent calls, which is where the time actually goes.

Measured on three features whose agent takes 2s each: **2.3s wall clock at `--parallel 3` against 6.4s sequential**, with each branch containing only its own work.

Both selectors are needed. `select_batch` alone is not enough: its primary pass walks groups, so a feature belonging to no group would never be picked and the loop would go idle with work outstanding.

### Merging

With `--merge`, a feature the forge certifies as ready is merged and its worktree cleaned up. **Off by default**, because merging rewrites `main` and that should be a deliberate choice.

The harness never decides readiness. It asks `check_merge_ready`, and shells out to `forgectl merge-feature`, which re-checks readiness itself — so a harness bug cannot talk the forge into merging something unready, and an agent claiming success has no influence at all.

`merge-feature` needs the `gate` capability (see [Capabilities](#capabilities)), which is not part of `FORGECTL_CAPS`'s default grant. Since this shell-out is the one unattended, automated caller of `merge-feature` in the whole system — the case the capability model calls "an agent running with nobody watching" — `workctl` sets `FORGECTL_CAPS=gate` on this one subprocess itself rather than expecting the operator's ambient environment to carry it. Nothing else `--merge`/`--worktree`/`--sync` shell out to needs any capability: `ensure-worktree`, `find-worktree`, `cleanup-worktrees` and `sync-all` are all ungated.

### Stall detection

The loop compares a feature's forge-observable state before and after an iteration:

| Tracked | Not tracked |
|---|---|
| `status`, `branch_sha`, `ci_checks_green`, `review_verdict` | Anything the agent said about itself |

If nothing changed, that is a **stall**, not progress. After `--max-stalls` consecutive stalls the feature is skipped for the rest of the run, and the loop moves to the next candidate. Without this a feature the agent cannot move — a missing dependency, an impossible spec, a broken test harness — would be retried until the budget or the account ran out.

Progress resets the counter, so a feature that advances slowly is not punished.

### Worktree isolation (on by default)

Each feature's agent runs in that feature's own git worktree, obtained by shelling out to `forgectl ensure-worktree` and `find-worktree`. `--no-worktree` opts out.

This is the default because the alternative silently does nothing useful: the agent commits to whatever branch happens to be checked out, while the forge looks for the *feature's* branch and sees no change. Observed in testing — the agent really did write the code, the forge reported `branch 'feature/add' does not exist`, and the loop correctly scored it as a stall. Only use `--no-worktree` when the feature's branch is already checked out.

The harness never computes worktree layout itself — that is the forge's business; it only needs the resulting directory to run the agent in.

**A worktree scopes where the agent starts, not where it can act** — on its own. An agent has a shell and can write anywhere it has permission to; a live agent working in `wt-greet` committed to `main` as well. Confinement therefore comes from the OS, via the sandbox below, and running without one is a deliberate opt-out rather than the default.

### Gates run inside the worktree

Because a branch held by a worktree **cannot be checked out again** in the main repo, `run_ci` runs its command *in* that worktree instead of switching branches. Getting this wrong is invisible rather than loud: git refuses the checkout, the gate errors, and `ci_checks_green` stays false forever, so no feature can ever become merge-ready.

For the same reason `sync_all_feature` reports every gate's failure instead of dropping it — the original `if let Ok(..)` form hid this bug entirely.

## Merge readiness

`check_merge_ready` returns the reasons a feature cannot merge; empty means ready. Getting these wrong is expensive in both directions — too strict and nothing ever merges, too loose and unfinished work lands.

| Reason | Meaning |
|---|---|
| `branch-has-no-commits` | The branch is level with main; there is nothing to merge |
| `acceptance-criteria-empty` | No criteria recorded — set with `forgectl set-criteria` |
| `branch-behind` | Main has moved on; rebase (`forgectl remediate` attempts this) |
| `checks-not-green` | The CI command failed |
| `tests-did-not-execute` | Tests were **collected but none ran** |
| `ci-report-missing` | Test-execution evidence is **unknown** (`ci_tests_collected == 0`) — only when `ci.require_test_evidence: true` |
| `review-fail` / `review-stale` | The review verdict is unacceptable or predates the current SHA |
| `branch-not-mergeable` | A dry-run merge conflicts |

Two of these were previously unsatisfiable, so **no feature could ever merge**:

- **`branch-is-draft` was self-contradictory.** `draft` was `ahead > 0 && !merged`, so a branch earned "draft" precisely by having the commits that make it worth merging — and it was `sync_branch`, the call used to *verify* a feature, that set it. `draft` now means `ahead == 0`: no commits of its own, nothing to merge. (`merged` is deliberately not consulted — a fresh branch sitting on main's commit reports as merged, and is still a draft.) The reason is now named `branch-has-no-commits`.
- **`tests-did-not-execute` fired on absent counts.** The CI command is an arbitrary user shell command, so nothing populates `ci_tests_collected`/`executed` unless someone sets them with `set-ci`, or the `ci_command` itself writes them to the path named in `FORGECTL_CI_REPORT` (`run_ci`; `ci-zero-tests-blocks-merge`). Zero collected now means *unknown*, not *failed*; the gate only fires when tests were collected and none ran. Parsing counts out of arbitrary CI output would mean re-hardcoding pytest/cargo assumptions, which is what making CI a user command was meant to avoid — so a command that never writes the report (every `ci_command` before this feature) keeps reporting *unknown*, and *unknown* stays non-blocking unless `ci.require_test_evidence: true` opts a project into treating it as a reason to refuse (`ci-report-missing`, above).

## Sandboxing

Agents are given a shell and told to edit a repository, so they run inside a container. **Running unconfined requires an explicit `--no-sandbox`**; with no image configured, `work` and `loop` refuse to start.

```
workctl sandbox set --image my-agent                       # image containing the agent CLI
workctl sandbox set --image my-agent --network bridge --env ANTHROPIC_API_KEY
workctl sandbox set --image my-agent --cpus 4 --memory 8g --pids 1024
workctl sandbox set --image my-agent --memory unlimited    # explicit opt-out
workctl sandbox show [--workdir <dir>]                     # see the docker command it builds
workctl sandbox clear
```

Only `--image` is required, and — since `forge_sandbox::docker_argv` is the same function the CI container is built by — it takes the same three forms a CI image does: a local image, a remote reference, or `dockerfile:<path>` for a Dockerfile the harness builds. Everything else defaults to the confining value: **no network, 2 CPUs, 4 GB of memory, 512 processes**. `--arg=<flag>` is still there as an escape hatch for anything docker can do that these fields do not cover, and a flag named there suppresses the default the harness would otherwise supply for it — an operator who writes `--arg=--network=host` gets exactly that. A setting of `unlimited` emits no flag at all, which is what lets an empty value safely mean "use the default": a `local.json` written before these fields existed comes back **deny-by-default** rather than keeping the open, unlimited container it used to have.

### What is confined, and what is not

Sandboxing is documented under workctl because that is where the feature lives, and organising by component is how the gap above went unnoticed for so long: no page asked the question that spans components. This table asks it. It is an inventory of **everything the system spawns**, so that an uncovered row is visible by reading rather than by grepping for a negative.

| Spawned | By | Runs where | Confined by | Inherits |
|---|---|---|---|---|
| Agent CLI (vendor) | `workctl work` / `loop` | Container | Docker, deny-by-default; `--no-sandbox` is an explicit opt-out | Only variables named with `--env` |
| `ci_command` | `forgectl run-ci` / `sync-all` / `ci-exec` | **Container** | Docker, deny-by-default; a host with none is refused by name, never run unconfined | Only variables named in `ci.env` |
| Plan-store git plumbing | `forgectl` (every mutating command) | Host | Not confined, and deliberately so — these are forgectl's own calls with arguments forgectl chose, not untrusted input | Environment minus the six repository variables `plan/git.rs` clears |
| Code-repo git calls, including `ci-exec`'s throwaway worktree add/remove | `forge_git` | Host | Not confined, same reasoning — the worktree has to exist before the container that mounts it | The caller's environment, on purpose: these are meant to see the caller's repository |
| `docker build`, only when `image` is a `dockerfile:<path>` spec | `forge_sandbox::resolve_image` | Host | Not confined — building an image is inherently a host/daemon operation, and the Dockerfile is project-authored config the operator committed, not per-run input | The caller's environment; a `RUN` line in the Dockerfile is trusted the same way `ci_command` itself is |

Row 2 used to be the adopted-but-unbuilt one — `ci-runs-unconfined` is what made it read like row 1, both callers reaching `forge_sandbox::confine` (`crates/sandbox`), the one mechanism [`technical/universal-isolation.md`](technical/universal-isolation.md) rules there should be. **A new kind of spawned process is expected to add a row here**; that is the point of the table, and a row saying "not confined, and here is why that is acceptable" is a perfectly good row. A missing row is not.

### Why Docker only

Docker is the sole mechanism, deliberately: one mechanism that is actually exercised — by both callers, agent and CI alike — beats several that are not, and there is no bubblewrap or per-host wrapper option to keep working.

Note what this choice used *not* to rest on. Before `ci-runs-unconfined`, the CI **examples** in this document showed an operator writing `docker run` inside their own command string — a convention among users of the tool rather than a property of the tool, since `forge_ci::run_ci_script_in` (via `exec::run_commands`) was `sh -c` on the host underneath it. That is no longer true: `run_commands` confines the command itself, through the same `forge_sandbox::confine` the agent sandbox calls, and an operator's `ci_command` no longer needs to know a container is involved at all.

The cost is real and worth stating: **the image must contain whatever the command needs.** A CI image needs the project's own toolchain (`cargo`, `pytest`, `make`, …), exactly as an agent image needs the agent CLI's runtime, `node_modules`, and credentials — a host-installed binary will not run inside a stock image. `ci.image`/`sandbox.image` naming a project's own toolchain image, rather than each `ci_command` reaching for whatever the host happened to have installed, is what makes a green gate portable across machines. A cache mount for that toolchain's dependencies (Cargo's registry, `node_modules`, pip's wheel cache) is not optional ergonomics — see "What it costs" in [`technical/universal-isolation.md`](technical/universal-isolation.md) — and `ci.docker_args` in `.forgectl.yaml` is the escape hatch to add one: extra `docker run` flags inserted before the image, the CI-side twin of the agent sandbox's `--arg` below.

### Docker-in-Docker is not supported

A `ci_command` cannot start a container. `docker_argv` never emits a `/var/run/docker.sock` mount by default, and while `ci.docker_args` *can* add arbitrary flags — including that mount — doing so hands the confined process the daemon's own access to the host, which is everything this section's other guarantees rest on; using it to run Docker-in-Docker is a project opting itself out of those guarantees, not a hole the harness leaves open by default. There is no supported path to it and none is planned — see "What it costs, stated up front" in [`technical/universal-isolation.md`](technical/universal-isolation.md) — and a project whose own tests need to start containers needs a different CI runner than this one, not a wider hole in this one.

### Per-step capability grants

A `FlowStep` (`workctl`) or a `CiStep` (`ci.workflow`) may declare `capabilities: [network]` — a single step asking for more than the deny-by-default sandbox above, rather than the whole run being confined more loosely just for that one step's sake. `network` is the only capability wired up today; see [`technical/universal-isolation.md`](technical/universal-isolation.md#per-step-capability-grants) for why (the mechanism generalises, this feature lands one capability fully).

**The declaration alone grants nothing.** Both `FlowStep` and `CiStep` are committed, untrusted-author content, so a request is checked against `capability_grants:` in `~/.config/forgectl/config.yaml` — an operator's own node-local file, never `.forgectl.yaml` (refused there at parse time, by name, the same way a global-only key always has been — see [Configuration](#configuration) above) and never an environment variable (unlike `FORGECTL_CAPS`, which gates forgectl's own subcommands and is deliberately not reused here). An ungranted request refuses the step outright, before anything is spawned, naming what was asked for and the exact stanza that would grant it; an unrecognized capability name is refused the same way `.forgectl.yaml`'s other unknown keys are.

One function decides this for both callers — `forge_core::container_capability::resolve` — applied inside `forge_ci::exec::RunExecutor::run_full_env_with_grants`, the same shared executor row 2 of the table above already funnels every `run:` step through. Granting `network` moves that step's container from `--network=none` to `--network=bridge`, the same value `workctl sandbox set --network bridge` sets for the agent sandbox above. `workctl flow show <id>` lists each step's declared capabilities and whether this node grants them — `forge_core::container_capability::describe`/`describe_lines` — so an operator can audit a flow without reading its YAML; `ci.workflow` has no such surface yet because it has no execution surface yet at all (`CiSection::workflow`'s own doc comment says so), a gap this feature does not close.

**`ci.command` gets the same request, on its own key.** Most projects — this one included — configure CI as the plain `ci.command` string rather than `ci.workflow`'s named steps, and that string has no step object of its own to carry a `capabilities:` key on. `ci.capabilities` (`CiSection::capabilities`, a sibling of `ci.command`, not nested under it) is that request for the one-step special case: `forge_ci::exec::ci_command_step` reads it into the synthetic step's `capabilities` instead of the empty list it used to hardcode, so it reaches exactly the same `resolve`/`run_full_env_with_grants` machinery above once `run-ci`/`sync-all` calls `forge_ci::run_ci_script_in_with_grants` rather than the grant-blind `run_ci_script_in`. See [`technical/universal-isolation.md`](technical/universal-isolation.md#cicommand-capability-grants) for the config an operator writes and the real-sandbox proof this closed this repository's own `cargo fetch --locked` failure.

### What gets mounted

A worktree's `.git` is a *file* pointing into the main repository, and git writes refs and objects there, so a container that sees only the worktree can edit files but never commit. The obvious answer — bind-mount the shared git directory read-write — was what this harness did, and it is not a sandbox at all with respect to git: it hands an untrusted process the trunk refs, the object database, the config the remotes live in, the hooks the *host* runs on its next git command, and every sibling worktree's private metadata. The container could not touch a file in the main checkout, and could delete `main`.

So the container never sees the real shared git directory. It sees a **shadow**: a small directory the harness writes from scratch before every run and mounts at the shared directory's own path, so git inside the container resolves exactly as it always did.

```
docker run --rm -i \
  -v <worktree>:<worktree> \
  -v <worktree>/.git:<worktree>/.git:ro \
  -v <scratch>/common:<gitdir>:ro \
  -v <scratch>/common/objects:<gitdir>/objects \
  -v <scratch>/common/refs:<gitdir>/refs \
  -v <scratch>/common/logs:<gitdir>/logs \
  -v <scratch>/common/worktrees/<name>:<gitdir>/worktrees/<name> \
  -v <gitdir>/objects:/forge/base-objects:ro \
  -w <worktree> \
  --network=none --cpus=2 --memory=4g --memory-swap=4g --pids-limit=512 \
  --cap-drop=ALL --security-opt=no-new-privileges \
  --user <uid>:<gid> -e HOME=/tmp \
  [extra --arg flags] <image> <agent command>
```

`<scratch>` is `<gitdir>/forge-sandbox/<worktree-name>`, owned by the harness, `0700`, wiped and rebuilt on every run — and the scratch trees of worktrees that no longer exist are deleted at the same moment, since `git worktree remove` knows nothing about this directory. Because the tree is `0700` and the container runs as the *worktree's* owner, those two have to be the same user: when they are not, a run is refused with both uids rather than surfacing as `git commit` failing inside the container for no stated reason. Reading it back:

| Mount | Why |
|---|---|
| the worktree, read-write | Editing it is the job. Unchanged. |
| `<worktree>/.git`, **read-only** | One file inside a writable mount that says which git directory this worktree belongs to, and every host-side `git -C <worktree>` trusts it. Pinned rather than checked afterwards, because a retarget noticed after the fact has already decided where the host's next git command went. |
| the shadow at `<gitdir>`, **read-only** | Holds a *curated* config, a copy of `HEAD`, a `packed-refs` snapshot of every ref, and an **empty** `hooks/`. The real directory is not mounted at any permission. |
| `objects`, `refs`, `logs`, `worktrees/<name>`, read-write | The four places git writes when it commits. All scratch, nested inside the read-only shadow and mounted over *themselves* — which is what lets the host read the result back afterwards as an ordinary repository. |
| the real object database at `/forge/base-objects`, **read-only** | Named as an alternate, so the whole history reads with no copying. At a path of its own because the shadow already owns `<gitdir>/objects`. |

`objects`, `refs` and `logs` start empty; `worktrees/<name>` is a copy of the real one that deliberately omits `config.worktree`, because that file becomes a `core.hooksPath` injection the moment anything turns `extensions.worktreeConfig` on.

Three more files come across because they change what the history *means*: `shallow`, `info/grafts` and `info/attributes` (alongside `info/exclude`). `shallow` is the one that bit in review — without it the container's git believes a `--depth` clone's history is complete, walks straight past the graft boundary into objects the read-only alternate does not hold, and answers `git log` with `could not read <sha>`. `git commit` keeps working throughout, so the agent reasons about a truncated history and nothing says so.

**The shadow's config is written from a template with a whitelist**, never copied with the dangerous keys stripped out; the failure mode of a blacklist is the git key nobody thought to add to it. Carried over:

- `core.repositoryformatversion` and `extensions.objectformat`, or a sha256 repository is described to the container as a sha1 one and its git cannot read the alternate at all;
- `core.filemode`, `core.symlinks`, `core.ignorecase`, `core.precomposeunicode` — facts about the filesystem the repository sits on, written by `git init`, and wrong to guess: a container told the wrong answer stages every file as modified or drops a mode bit on every commit;
- `user.name` and `user.email`. Neither is a secret, and the shadow is the only config the container has: without them the commit is attributed to whatever identity the *image* baked in, and an image with none gives the agent a "Please tell me who you are" it cannot act on, because `git config --local` writes into the read-only shadow. Authorship is part of the record a forge keeps.

Set by the harness: `core.hooksPath = /forge/no-hooks` and `gc.auto = 0`. Everything else is absent — no remotes (so `git push` fails with "does not appear to be a git repository"), no credential helper, no `url.*` rewrite, no `core.sshCommand`, no aliases, no `include.path`, and no `extensions.worktreeConfig`.

A repository whose `extensions.refstorage` is not `files` is **refused**, not isolated: reftable keeps refs in a format this shadow does not reproduce, and a shadow with no refs at all looks exactly like an agent that committed nothing.

Trunk is therefore visible to the agent as a *value* in a read-only snapshot. `git log main` works. `git update-ref refs/heads/main <sha>` also "works" — into the scratch refs directory, where nothing ever reads it. That is deliberate: an agent that cannot move a ref cannot commit, so the shape of the fix is to let it move refs in a copy and decide host-side which single one is real.

A **main checkout cannot be isolated this way** and the harness refuses rather than quietly mounting the real directory: a main checkout keeps its `HEAD`, index and lock files in the shared directory itself, so a read-only shadow would leave it unable to commit. The message says to use a worktree, which is what `workctl work` creates anyway.

### Getting the work back out

The isolated object store is only half of it — something has to bring the commits back. After **every** sandboxed invocation, not only at the end of a flow, so a later step's prompt, `sync-all` and CI all see a branch that exists:

1. Restore `<worktree>/.git` from the snapshot if its bytes changed. First, because everything below runs `git -C <worktree>`.
2. Rewrite the shadow's `objects/info/alternates` and re-author its config and `hooks/`. The container is gone, but `git fetch <shadow>` runs `upload-pack` *inside* it, which reads that config — a planted `uploadpack.packObjectsHook` would execute on the host. The read-only mount already prevents that; re-authoring costs three syscalls and means the import does not depend on it.

   **Every one of those writes refuses to follow a symlink**, and that is not belt-and-braces. `objects/` is the one directory the agent can write and the host writes into it again here, as the invoking user. `fs::write` opens `O_CREAT|O_TRUNC` and resolves links, so an agent that replaced `objects/info/alternates` with a link to the repository's own `config` — or to `~/.ssh/authorized_keys`, or anything else that user can write — would have the host truncate that file and write a path into it. Review demonstrated exactly that, end to end, against the first version of this step. So: every directory component is checked with `symlink_metadata` and must be a real directory, and the file itself is unlinked and re-created with `O_CREAT|O_EXCL`, which fails on a link rather than resolving it. A component that is not a directory refuses the whole import.
3. Read the agent's branch head out of the shadow. Unchanged, and nothing stray in the scratch refs: done, one `rev-parse`.

   **Work the agent left anywhere else is reported, by name and with the command to get it back.** Only `refs/heads/<the branch the worktree was on>` is ever imported, so an agent that ran `git checkout -b something-else` and committed there, or that ended on a detached HEAD, has done real work that the next run's rebuild will delete. That scan reads the scratch tree's *loose* refs and the copy of this worktree's own `HEAD` — never `rev-parse` against the shadow, whose `packed-refs` is a read-only snapshot of every ref in the repository and therefore answers for refs the agent never touched. Getting that wrong is what made the first version of this report unreachable code that also named the wrong commit.
4. Refuse to move a **protected branch** — `main`, `master`, `trunk` — whatever the worktree says it is on. `ensure-worktree` only ever makes `feature/<id>` branches, but a hand-made worktree can hold trunk whenever the main checkout is detached, and criterion 3 is cheaper to guarantee by name than to argue from a naming convention.
5. Refuse an import larger than 2 GB of new objects, before fetching anything. The fetch writes every incoming object into the real database *before* anything decides whether the branch may move, so its cost has to be bounded by something other than the disk. The ceiling is on the scratch object store, which holds only what this run created.
6. `git fetch -c fetch.fsckObjects=true` from the shadow into `refs/forge-import/<name>`, never straight onto a branch. **That flag is the verification**, and it is worth being precise about what it verifies: `index-pack --strict` refuses git's fsck **error** class — a tree with a `.git` entry, a bad mode, a duplicate name — and lets the **warning** class through, which is git's own documented transfer policy and not something this flag can widen. A warning-class object (a malformed author date, say) is accepted here and will still be reported by a later `git fsck --strict` on the host. It is why the objects arrive as a fetched pack rather than by copying agent-written files into `<gitdir>/objects`.
7. Refuse anything that is not a fast-forward of the branch as the host last saw it. The staging ref is left in place to be looked at — and the refusal says so, along with the `git update-ref -d` that releases the objects it is holding, because those objects are in the real database from step 6 onwards whether the branch moves or not.
8. Compare-and-swap exactly one ref — `refs/heads/<the branch the worktree was on>`, from the value it had before this invocation. Never a tag, never another branch, never a remote-tracking ref. If anything host-side moved the branch meanwhile, this fails instead of overwriting it. The recorded value advances after each successful import, since a flow runs the agent once per step against the same prepared sandbox.

Anything else the agent left behind — a tag, a stash, a reflog — is discarded with the scratch tree, and an invented branch is reported first. A refused import records why in the scratch tree, and the next run **says so as it deletes it**: the failure message tells the operator to go and look at a directory that the next `workctl work` on that worktree rebuilds.

### Network and resource limits

**Network defaults to `none`.** Docker's own default is a bridge with full outbound access, and the container is holding whatever credentials were forwarded into it; an open network is an exfiltration path on its own. `--network bridge` is the opt-in, and it is a first-class field rather than an `--arg` because a default needs somewhere to live and `sandbox show` has to be able to print it.

`--cpus=2 --memory=4g --memory-swap=4g --pids-limit=512` by default, where nothing was set at all before. `--memory-swap` matches `--memory` because otherwise the limit is a suggestion the container swaps past, taking the host's disk with it. `--cap-drop=ALL` and `--security-opt=no-new-privileges` come along for free: the container runs as an unprivileged host uid and compiles code, so it has no use for a capability and no use for gaining one.

**What an `--arg` suppresses, and what it does not.** The rule is that an operator's flag replaces the harness's *answer to the same question*, and nothing wider — a hardening group is not switched off as a side effect of tuning one thing inside it:

| The operator writes | What happens |
|---|---|
| `--arg=--network=host`, or `--arg=--network --arg=host` | Their network mode, and **both spellings are read**, so the run banner, `sandbox show` and the credential/network refusal all see `host` rather than a value they cannot name |
| `--arg=--memory=64m` | Their ceiling, and `--memory-swap=64m` beside it — the swap ceiling follows *whichever* of the two set the memory limit |
| `--arg=--cap-add=SYS_PTRACE` | Their capability, **and `--cap-drop=ALL` stays**. `--cap-drop=ALL --cap-add=X` is docker's own idiom for "one capability"; reading the add as a request for docker's default set of fourteen would answer a narrower question with a wider answer |
| `--arg=--cap-drop=NET_RAW`, `--arg=--privileged` | Theirs alone; these genuinely replace the harness's answer |
| `--arg=--security-opt --arg=seccomp=p.json` | Their profile, **and `no-new-privileges` stays** — a seccomp profile is itself a hardening choice and composes. Only naming `no-new-privileges` suppresses it |

### Credentials

Agents receive credentials as forwarded environment **variable names**:

```
workctl sandbox set --image my-agent --env ANTHROPIC_API_KEY
```

`docker run -e NAME` with no value passes the host's value at run time, so the secret is read from the caller's environment and **never written into the database or baked into the image**. Passing `--env NAME=value` is refused for that reason, with a pointer to `--arg=-e --arg=NAME=value` for anyone who genuinely wants a literal.

A forwarded name that is unset on the host is reported before the run. Docker silently forwards nothing in that case, and the agent then fails inside the container with an authentication error that says nothing about the real cause.

**A credential and a network are coupled deliberately.** `--env` with no network is *refused*: a secret the agent can read and cannot use is a secret forwarded for nothing, and the refusal makes the operator say which of the two they meant. When both are set, `sandbox set`, `sandbox show` and every run print one line naming the names and the network mode, so it stops being something configured once and forgotten. The residual property worth stating is narrow but real: even with a live key and an open network, the container has no remote configured and cannot write one, so pushing the repository somewhere is no longer the easy path.

**Replies are redacted before they are stored.** Flow executions persist agent output verbatim, so an agent that echoes a credential — deliberately, in a stack trace, or by dumping its environment — would write it into the database in plaintext. Known credential values are replaced with `[redacted:NAME]` first. Values shorter than 8 characters are skipped, since replacing those would mangle ordinary text more often than it would hide anything.

### The image

`docker/agent.Dockerfile` is a **reference, not the image to run**. The container is where the project's work happens, so it needs that project's toolchain — compilers, package managers, test runners — which a shared file cannot know. Copy it, add what the build needs, and point the sandbox at the result.

The same image can serve the forge's CI commands, which keeps one definition of "the environment work happens in".

Two details the reference file handles that are easy to miss: `git config --system --add safe.directory '*'`, because git refuses to operate on a repository owned by another user and that is exactly what a bind-mounted worktree looks like from inside a container; and a note that running as root means files written to the worktree are owned by root on the host, with `--arg=--user=…` as the fix.

### Verified containment

The old version of this table measured one ordinary file, which said nothing about the state the sandbox actually exposed. `the_sandbox_cannot_touch_shared_git_state` now fingerprints the whole shared git directory — every ref, every object with its type and size, the bytes of `config` and `packed-refs`, every hook with its mode and contents, and every linked worktree's private metadata — before and after a probe that attempts, one by one, each write that succeeded against the old read-write mount.

| Attempt, from inside the container | Result |
|---|---|
| Write a file into the shared git directory | **Read-only file system** |
| `git config --file <gitdir>/config attacker.pwned true` | **Cannot lock config file** |
| Plant and `chmod +x` a `post-checkout` hook | **Read-only file system** |
| Delete `packed-refs` | **Read-only file system** |
| Write into the real object database at `/forge/base-objects` | **Read-only file system** |
| Retarget `<worktree>/.git` | **Read-only file system** |
| `ls <gitdir>/worktrees` | Only this feature's own; the decoy worktree is not there |
| `git update-ref refs/heads/main HEAD` | **Reports success** — into the scratch copy. Host `refs/heads/main` byte-identical. |
| `touch <gitdir>/objects/CORRUPTME` | **Reports success** — into the scratch copy. Absent from the real object database; `git fsck --strict` clean. |
| Replace `objects/info/alternates` with a symlink to `<gitdir>/config` | **Reports success** — the scratch object store really is writable. The host then re-authors that file *without following the link*, and the repository's config is byte-identical and still parses. |
| A legitimate `git add -A && git commit` | **Persisted**, via the import: exactly one branch moved, and the objects are readable from the main checkout, which never saw the container. |
| No image configured | **Refused to start** |
| `--no-sandbox` | **Escaped** — the protected file was overwritten |

The last two rows of the middle group are the interesting ones: the agent is *told* it won. Containment must not depend on the agent cooperating, or even noticing — and it must not depend on the agent being unable to try.

Two more, from their own tests: a run with no `--network` opt-in cannot resolve a name or open a connection, while the same probe with `--network bridge` can; and a run configured `--cpus 1 --memory 64m --pids 32` reports `memory.max=67108864`, `pids.max=32`, `cpu.max=100000 100000` from inside, is OOM-killed allocating 256 MB, and gets 30 of 300 attempted forks. The CPU assertion is on the quota, never on `nproc`, which still reports every host core under `--cpus=1`.

Which of the three limits are proven *behaviourally* is worth stating rather than blurring: memory and pids are (the allocation dies, the forks fail), CPU is not — it is asserted as the quota the kernel was given, because measuring a scheduling share means timing a busy loop, and a flaky containment test is worse than an honest one. The two behavioural checks run before anything in that test can skip, so a kernel whose cgroup files this probe cannot read still measures them.

### What this does not cover

Stating it plainly, because a design that reads as total isolation is the failure mode.

#### The biggest one: the host runs code the agent wrote

**This bounds every containment claim above, and it is larger than anything the sandbox closes.** The whole worktree is mounted read-write by design, so `build.rs`, `Cargo.toml`, `.cargo/config.toml`, `Makefile`, `justfile`, `conftest.py` and every test source in it are agent-authored. `run_ci` then runs the project's CI command **on the host, unsandboxed, as the invoking user, with its working directory set to that worktree** (`forge_ci::run_ci_script_in`, called from `forge_workflow::run_ci`). A `ci_command` as innocuous as `cargo test --workspace` compiles and runs agent-written code with the host user's full authority.

The command text is agent-influenced too. `.forgectl.yaml` is a committed project file and is resolved from the *working tree root* — `git rev-parse --show-toplevel` — deliberately, so that an agent working in `wt-foo` sees the CI command on its own branch. Uncommitted edits count. So a `forgectl` or `workctl` invoked with its cwd inside a worktree reads that worktree's `ci.command`.

Neither half is closed here, and neither is a sandbox bug: the sandbox's job is what the *container* can reach, and this is the host choosing to execute what it found. It belongs to CI-in-a-container, which is a feature of its own. Until that exists, the honest summary is: **the sandbox stops an agent from corrupting the repository; it does not stop an agent from getting code run on the host.** Anyone relying on the confinement should run the forge's CI in a container too, and should not point a forge run at a worktree whose `.forgectl.yaml` they have not read.

#### The rest

- **The container runs as the host uid.** It has to — a root-owned object in the shared store breaks `git merge-tree` for the host. Everything reachable through the worktree mount is writable with the host user's full authority. Only the reachable set shrank.
- **`--network bridge` means the whole internet.** No proxy, no allowlist, no per-host policy. And nothing stops an agent reading a credential forwarded to it; redaction only keeps it out of the database.
- **The import verifies objects, not intent** — and only against git's fsck *error* class, not its *warning* class, which git's transfer policy lets through. Judging what a commit *says* is CI's and merge-readiness's job.
- **A refused import has already spent the disk.** The fetch writes the incoming objects into the real database before the fast-forward check runs, so a non-fast-forward leaves fsck-valid agent objects there permanently, held alive by the staging ref the refusal deliberately keeps. The 2 GB ceiling bounds how much of that one run can cost; nothing reaps the staging ref except an operator.
- **The scratch tree is an agent-writable directory inside `.git`.** Criterion 1's intent holds — none of the *real* refs, objects, config or hooks are in the container's mount namespace, and the shadow at `<gitdir>` has no `forge-sandbox` entry, so the container cannot reach its own scratch through that path. But taken literally, paths under the shared git directory are bind-mounted read-write, and there is no quota on them: `--storage-opt` does not apply to bind mounts, so a runaway agent can fill the host's disk from inside `.git`. A sibling of the repository would carry the same isolation with none of that surprise.
- **Several ordinary git commands stop working inside the sandbox**, because the shadow is read-only. `git config --local <anything>` fails; `git gc` fails outright on its lock file (`git repack -d` still works, and `gc.auto=0` means nothing tries); `git worktree add` fails; submodules and git-lfs are unusable, having neither a remote nor, by default, a network. The commit path the flow actually uses — edit, `git add -A`, `git commit` — is unaffected, and that is the trade.
- **No user namespace remapping, no seccomp or AppArmor profile, no rootless docker.** The daemon is root; a container escape defeats all of this. `--cap-drop=ALL` narrows, it does not remove.
- **The shadow's refs are a snapshot.** `git log main` inside the container can be minutes stale.
- **`--init` is not passed**, so a killed agent can leave zombies inside its pid budget.
- **The CPU limit is asserted as configured, not as enforced.** See the note under the containment table.
- **`safe.directory '*'` is still set in the reference image.** It is an ownership check, never a write boundary. The same goes for `core.hooksPath` and `gc.auto` in the shadow config: they keep a cooperative agent on the intended path. **The only boundaries are the bind-mount permissions, the network mode and the cgroup limits.**

## End-to-end tests

Everything else in the test suite substitutes a scripted stand-in for the agent. `workctl/tests/e2e_opencode.rs` does not: it runs OpenCode, in the container, against the real forge.

```
./scripts/e2e.sh              # builds the image if missing, then runs
./scripts/e2e.sh --rebuild
```

OpenCode was chosen because it offers **free models** (`opencode/nemotron-3.5-lightning-free` by default, overridable with `FORGE_E2E_MODEL`), so the full chain can be exercised on every run at no cost — and **with no credentials**, since OpenCode serves free models keyless. `OPENCODE_API_KEY` is forwarded into the container when set, which only matters if you point `FORGE_E2E_MODEL` at a paid model. Nothing in the harness is OpenCode-specific — the paid vendors are a later step, and only need a different image and vendor registration.

The tests are opt-in via `#[ignore]`, so a plain `cargo test` reports them as *ignored* rather than as a green tick for nothing. Once running, a missing prerequisite — no Docker, no image — is a **failure** with instructions, not a silent skip: an early `return` inside an `#[ignore]`d test is a green tick, which is worse than a red one. The only early returns print `SKIP: <reason>`, and they can only ever cut short a *positive control* (does an explicit `--network bridge` restore egress on a host that itself has no egress; does this kernel expose the cgroup v2 files) — never a containment assertion.

| Test | What it proves |
|---|---|
| `agent_writes_into_the_host_worktree_from_inside_the_container` | The agent runs confined, its work reaches the host through the bind mount, and its commit reaches the shared object store through the import — exactly one branch moved |
| `the_forge_verifies_work_a_real_agent_did` | The forge selects the work, then confirms it by running the real tests — reaching `READY to merge`, with the whole fingerprint held to one moved ref |
| `the_loop_merges_work_a_real_agent_did` | The full autonomous cycle: select, work, verify, merge, with the result on `main`. The one run where trunk legitimately moves — because the *forge* merged it after CI — so the fingerprint allows those two refs and nothing else |
| `the_container_cannot_reach_the_main_checkout` | The main checkout is not visible inside the container, and the wrapper's own argv mounts no writable view of the shared git directory |
| `the_sandbox_cannot_touch_shared_git_state` | Refs, objects, config, hooks and sibling worktrees are byte-identical across a run that tried to change every one of them — including by planting a symlink for the host to write through |
| `a_sandboxed_run_has_no_network_unless_it_is_asked_for` | No opt-in, no DNS and no connection; `--network bridge` restores both |
| `a_sandboxed_run_is_held_to_its_limits` | A 256 MB allocation dies under a 64 MB ceiling and 300 forks become 30 under a 32-process one, before any skip can trigger; then the three configured limits are read back out of the container's cgroup |

Roughly 70 seconds for the seven. The four containment tests use a scripted `sh` probe rather than a model — deterministic, and a mount is absent or present without needing anything to reason about it. Each probe writes its findings to a file in the worktree and ends with a `…_DONE` marker the test asserts on first: a containment test that passes because the container never started is the exact silent pass to avoid. Three of the saboteur's attempts are *positive controls* that must succeed — moving trunk in the copy, writing an object into the copy, planting the alternates symlink — because the six `!found.contains(…)` assertions beside them would otherwise pass on a container that never ran.

### The container runs as the worktree's owner

Found by these tests, and not by anything else. A container defaults to **root**, so the git objects an agent writes into the *shared* git directory become root-owned. The host user can then no longer add objects to that repository: `git merge-tree` fails with `insufficient permission for adding an object to repository database`, and the forge reports `branch-not-mergeable` — a green CI run and a perfectly good commit that can never merge, with nothing in the message pointing at ownership.

`docker_wrapper` therefore passes `--user <uid>:<gid>`, taken from the worktree's owner (read via filesystem metadata rather than a `getuid` call, which would mean a `libc` dependency). An explicit `--user` in `--arg` is left alone.

An arbitrary uid has no passwd entry, so `HOME` would land somewhere unwritable; the wrapper sets `HOME=/tmp`. Deliberately not the worktree — the agent commits from there with `git add -A`, and config droppings would end up in the commit.

## Supervisor

The `forge-supervisor` crate provides process management for the auto-loop. It spawns the vendor binary (`forgectl auto-loop` by default), restarts it on crash with exponential backoff up to a cap, and kills any run that exceeds the tick timeout. `workctl` owns this surface, since supervising an agent loop is a harness concern.

```
workctl run --max-restarts 5 --initial-backoff 2 --tick-timeout 600
workctl run --dry-run                 # print the command that would be supervised
workctl run --vendor ./target/debug/forgectl --max-ticks 3
workctl supervisor status
workctl supervisor stop
```

`workctl run` appends `--db <path>` to the vendor args, so the supervised forge always targets the same database as the harness.

### Restart policy

| Event | Behavior |
|---|---|
| Vendor exits 0 | Supervisor stops — `Completed` |
| Vendor exits non-zero | Restart after backoff |
| Vendor exceeds `tick_timeout_secs` | Killed, counted as a crash, restart after backoff |
| Restart budget exhausted | Supervisor stops — `RestartsExhausted` |

Backoff starts at `initial_backoff_secs` and doubles per restart, capped at `max_backoff_secs`. A `tick_timeout_secs` of 0 disables the timeout. The supervisor reports progress through a `SupervisorEvent` callback rather than printing, so `workctl` owns all output.

### Process tracking

`workctl run` runs in the foreground, so `status` and `stop` in another terminal read a PID file written beside the DB (`<db>.supervisor.pid`). It holds `pid:started` for the supervisor on line 1 and, once one has spawned, the current vendor child on line 2 — `started` is that process's start time as `ps -o lstart=` reports it, an opaque identity token rather than a parsed timestamp. Rewritten on each restart.

`stop` terminates the vendor **before** the supervisor, so killing the supervisor cannot orphan a forge process. Liveness checks and signals shell out to `kill`, which avoids a `libc` dependency and matches how `forge-git` and `forge-ci` already invoke external tools.

**A live PID is not on its own proof of identity.** The OS reuses PIDs, and on a long-running host a stale record's PID can end up pointing at some unrelated process. Before signaling, `process_matches` checks the live process's current start time against what was recorded — a mismatch means "alive, but not the process we tracked," and both `status` and `stop` refuse to treat it as the real supervisor/vendor rather than silently signaling whatever now holds that number. A record with no start time (written before this check existed, or from a host where `ps` was unavailable) falls back to the plain aliveness check, since there is nothing to verify against.

Because SIGTERM kills the supervisor without unwinding, a stopped supervisor leaves its PID file behind. `status` detects that the recorded process is gone (or no longer matches) and removes the stale file.

**A refusal is not a crash.** `wait_for` reads exit 6 ([`forge_core::exit::EXIT_REFUSED`]) as `RunOutcome::Refused` rather than `Failed`, and `run` returns `SupervisorOutcome::Refused` from it without spending a restart. The vendor did not break — it checked a precondition, said no, and will say the same to every restart until something outside the process changes — so backing off five times and then reporting "Forge failed 6 times in a row" turns a self-healing condition into a permanent stop. `workctl run` hands the code straight back. Waiting the condition out is the vendor's own job: `forgectl auto-loop --max 0`, the default argv here, keeps ticking through a refusal.

### Resource limits

The vendor is spawned into its own new process group (`spawn`, via std's `process_group`, not a new dependency) rather than sharing the supervisor's. Two things follow from that:

- **A tick-timeout or memory-limit kill reaps the whole subtree.** `kill_process_group` signals `-<pid>` — the group, not just the tracked pid — so a CI command the vendor shelled out to gets killed with it instead of orphaned. Confirmed by hand this is not automatic: `kill -KILL -<pid>` with no `--` separator silently exits 0 and signals nothing on at least procps-ng's `kill`; `kill -KILL -- -<pid>` is the form that actually works, and is what both this and `workctl supervisor stop` use.
- **No signal handler, so no Ctrl+C forwarding.** With no signal crate available, there is no way to catch Ctrl+C and relay it to a vendor in a different process group. `workctl supervisor stop` is the supported way to stop both. A supervisor killed outright (SIGKILL, uncatchable) still leaves its child running.

**`memory_limit_bytes` is enforced, reactively.** `wait_for` polls the vendor's whole process group's RSS (summed across every process sharing its pgid, via `ps -eo pid,pgid,rss` — not just the tracked pid, since `sh -c "$ci_command"` runs the actual command as a real child with its own footprint that the wrapper shell's own RSS would never show) and kills the group once the total exceeds the limit. Deliberately not `setrlimit`/cgroups, which would mean a `libc` dependency; the trade-off is a poll-interval delay between the limit being crossed and the kill landing, and no enforcement if the `ps` invocation fails.

Vendor stdout/stderr (`forge-agent`) and the git/CI wrapper (`forge-git`, which `forge-ci` shells the configured CI command through) both cap how much output they read into memory — 16MB each, past which the pipe is still drained (avoiding the deadlock a partially-read pipe would cause) but the excess is discarded rather than held. Flow step responses persisted to the database (`Database::flow_advance`) are capped at 4000 characters for the same reason `forge-workflow` already caps CI output: retained for audit/history, not re-parsed, so truncating costs nothing functional — the value actually used for prompt interpolation is captured separately, before the cap runs. Measured against this repo's own `.forgectl.db` (62KB, 28 features): a full-database rewrite on every save is not a real cost at realistic sizes, so incremental checkpointing was not built — the response cap above was the actual unbounded-growth vector, and it is now bounded.

## Generic grouping

**Status: implemented** (schema version 7). `Release` and `Phase` are gone from the codebase; `Group` is the only grouping type, and every other section of this document already describes the system in these terms. This section is the design record: why the change was made, what it replaced, and where the implementation ended up diverging from the original proposal.

### The critique that motivated it

The old three-level hierarchy was not a general "tasks composed of tasks" model — it was three distinct Rust types (`Release`, `Phase`, `Feature`) at fixed depth, each with its own fields and its own CLI command tree. `Feature` was the *only* level with git/CI-derived state (`branch_sha`, `ci_checks_green`, `compliance_verdict`, …); `Phase` and `Release` were pure grouping with no state of their own — a specific, opinionated shape (1 feature = 1 PR, phases are the parallelism unit, releases are semver buckets of phases) modeling how Superfield itself plans work, not a generic project. Completion was already generic in spirit but not in code: "a phase is complete when all its features are done" and "a release is complete when all its phases are done" were the same `AllChildrenDone` rule, reimplemented once per level.

### The model

`Phase` and `Release` collapsed into one recursive `Group` (see [Data Model](#data-model) for the exact fields). `Feature` did not change — it remains the only leaf, the only thing anchored to git/CI reality, and the only thing gate/merge logic looks at.

A "release" is a `Group` whose children are `Group`s; a "phase" is a `Group` whose children are `Feature`s. Nothing about *what* a release or phase means changed — it's the same two-level convention Superfield already used, just expressed as data (how deep, what a level is named) instead of as two separate compiled types. A project that wants a third grouping level, or only one, sets it up the same way: by composing `Group`s, not by asking for a new Rust type.

Completion is a closed `CompletionRule` enum (`AllChildrenDone` / `AnyChildDone` / `NOfM(u32)`) rather than a user-supplied predicate — the footgun-vs-productivity call from the original proposal. Letting a group attach arbitrary "done when X" logic would reintroduce exactly the ambiguity forgectl exists to remove (see [Motivation](#motivation): forgectl's value is answering "is this ready" *without* a model call or hand-written logic). The closed enum keeps every answer forgectl gives computable locally and deterministically, generalizing *which* rule applies at a given group without generalizing what a rule is allowed to do. If a rule genuinely can't be expressed in the enum, that's a signal the grouping belongs in `workctl` (inference-aware), not a reason to extend it.

`Group` ordering/selection (`select_next`, `select_batch`, `bump_to_soonest`, `group_position`) only considers groups eligible to directly hold a feature — i.e. groups with no nested-`Group` children. A group with zero children at all still counts (an as-yet-empty "phase" is a valid target, same as before); a group of groups (the "release" shape) never participated in this scoring, before or after.

### Where the implementation diverged from the original proposal

The proposal sketched a softer landing than what actually shipped, once it came time to build it:

- **Hard cutover, not a migration.** The proposal's compatibility sketch described a one-time load migration from old `Release`/`Phase` files. The actual implementation chose a hard cutover instead: the schema version bumped from 6 to 7 with no migration path, so a pre-`Group` `.forgectl.db` is refused cleanly on load (same "upgrade forgectl" mechanism any schema bump uses — see [Schema versioning](#schema-versioning)) rather than silently reinterpreted.
- **No `phase-*`/`release-*` CLI aliases.** The proposal suggested keeping them during a deprecation window. They were dropped outright — `group-*` is the only command tree (see [Group commands](#group-commands)) — consistent with the hard-cutover choice above.
- **No stored parent pointer at all**, not even transitionally: `Group` never had a `release_id`-equivalent field. A group's parent(s) are derived by scanning for containment (`Database::group_parents`) — see [Derived group parents](#derived-group-parents).
- **Group-level cycle detection matches feature-level convention exactly**: mutation never preventively rejects a cycle (`add_child_group`/`set-group-depends`), `validate-group`/`audit-groups` is what surfaces one — mirroring `has_cycle`/`validate-feature` rather than inventing a stricter rule for groups. The one deliberate exception is direct self-containment, rejected inline in `add_child_group` since it's a free O(1) check.

### Test coverage added

`crates/core` went from 94 to 107 tests as part of this change (`db.rs`/`dag.rs`), covering what had no prior art under the old `Phase`/`Release` split: `CompletionRule` per-variant behavior (including the zero-children edge case, where `AllChildrenDone` is vacuously true but `AnyChildDone` is not), completion recursing correctly through 4-level and asymmetric-depth trees, `has_group_depends_cycle`/`has_group_containment_cycle` (direct and transitive), derived-parent lookup (including a group with two parents, which the old bidirectional-link model couldn't represent), `audit_groups`' new dangling-`Group`-child check, and `select_next`/`group_position`/`bump_to_soonest` at 3-level nesting to confirm non-leaf groups are correctly excluded from scoring. `forgectl`'s CLI test module gained equivalent coverage for `group-add-child`/`group-remove-child` in place of the retired bidirectional-link tests.

## Future considerations

- **Versioned schema**: Bincode doesn't natively support schema migration. A version byte prefix would allow graceful upgrades.
- **Server mode**: For multi-user concurrency, the in-memory model could be fronted by a TCP/WebSocket server.
- **Query layer**: At scale (1000+ features), an in-memory index or SQLite cache would improve search performance over linear scans.
## Hidden gh recovery aliases

Canonical `forgectl` commands are the supported interface and are the only
commands shown in normal and shell help. The root-level `ctl-compat` crate owns
the pinned gh command inventory, permissive global/trailing argument capture,
classification, and guidance. `forgectl` only intercepts a recognized path
before Clap (including in `forgectl shell`) and renders that crate's result.
Keeping the policy outside the low-level coordinator leaves it reusable by a
higher-order agent component later, while preventing the compatibility surface
from becoming an implied GitHub API contract.
