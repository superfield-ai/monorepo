# Continuation prompt for the next agent

## Current project state

The project is `forgectl`, a Rust CLI tool for local engineering project coordination. It is a Cargo workspace (root `[workspace]`, `members = ["crates/*", "workctl"]`) producing **two binaries**:

| Crate | Path | Responsibility |
|---|---|---|
| `forge-core` | `crates/core` | Pure data model, persistence (bincode), DAG algorithms, deterministic checks |
| `forge-git` | `crates/git` | Git operations (run, worktree, branch, rev-parse, etc.) |
| `forge-ci` | `crates/ci` | CI/compliance gate execution via shell commands |
| `forge-workflow` | `crates/workflow` | Orchestration: sync feature state from git + CI into DB |
| `forge-flow` | `crates/flow` | YAML-based control flow |
| `forge-supervisor` | `crates/supervisor` | Auto-loop supervision: spawn, backoff restart, tick timeout |
| `forgectl` | `src/lib.rs` + `src/main.rs`, `src/bin/fctl.rs` | **Forge** CLI: features, phases, releases, CI, selection, worktrees, tick |
| `workctl` | `workctl/src/main.rs` | **Harness** CLI: skills, flows, supervisor |

## The architectural decision — RESOLVED and implemented

**forge** and **harness** are now separate binaries:

- **`forgectl` (forge)** — manages the plan, dependencies, selection, gates, worktree lifecycle. Inference-agnostic. Answers "what should be worked on next?" and "is this feature merge-ready?"
- **`workctl` (harness)** — drives the inference agent. Owns skills, flows, prompt injection, and supervision.

Both read/write the same DB file via `forge_core::Database::load`/`save`. `workctl` calls `forge-core` directly (no subprocess boundary) and touches only the `skills`, `flows`, and `flow_executions` tables. Since each process loads → mutates → saves the whole DB, **they must not run concurrently against one file.**

## What was completed

1. **Fixed the broken build.** `src/main.rs` had ~12 dangling `Commands::Skill*/Flow*/Supervise` match arms whose enum variants had already been deleted — the project did not compile. Handlers, imports, and stale shell-help lines removed.
2. **Added a real `[workspace]` table** to the root `Cargo.toml`. There wasn't one before; `crates/*` were plain path dependencies, so `cargo test --workspace` and `cargo clippy --workspace` did not do what the previous notes assumed.
3. **Created `workctl`** with nested subcommands: `skill register|update|list|show|delete`, `flow register|list|show|prompt|start|advance`, `supervisor status|stop`, and `run`.
4. **Moved `forge-flow` and `forge-supervisor`** from `forgectl`'s dependencies to `workctl`'s. `forgectl` no longer depends on either.
5. **Moved the skill/flow tests** to `workctl` and added two more: an end-to-end test that persists a DB to disk and drives a flow across three simulated invocations, and a missing-file error-path test.
6. **Fixed a data-loss bug** (found by smoke-testing, not by the test suite — see below).
7. **Updated `architecture.md`**: two-binary overview, data-flow diagram, corrected dependency tables, `workctl`-prefixed command tables, and a new persistence subsection on the bincode constraint.

### The data-loss bug

`FlowExecutedStep::parsed` was `Option<serde_json::Value>`. Bincode is not self-describing and cannot deserialize `Value` (its `Deserialize` calls `deserialize_any`). So the field **serialized fine and then made the entire database unloadable on the next run** — every table, not just flows. Any `workctl flow advance` on a `expect: json` step permanently bricked the DB.

Fixed by storing raw JSON text as `Option<String>`. Regression test: `persistence_roundtrip_after_json_flow_step` in `crates/core/src/db.rs`.

**Lesson worth carrying forward: never add a `serde_json::Value` or other `deserialize_any` type to a persisted struct.** Documented in `architecture.md` → Persistence → "Schema constraint: no self-describing types".

## Verification status

All green as of this handoff:

- `cargo test --workspace` — 102 tests across all crates, 0 failures.
- `cargo clippy --workspace --all-targets` — **zero warnings** (also cleaned 8 pre-existing ones in `forge-core`, `forge-flow`, `forge-git`).
- `forgectl --help` shows no skill/flow/supervisor commands.
- `workctl --help` shows skill/flow/supervisor commands.
- Manual smoke test: registered a skill + flow via `workctl`, ran a JSON-branching flow to completion, then confirmed `forgectl add-feature` on the same DB leaves `workctl`'s tables intact.

## Second session: supervisor implemented, bin targets fixed

8. **Fixed the duplicate bin target.** The forge CLI moved from `src/main.rs` into `src/lib.rs` (exposing `pub fn run()`), with two thin binaries over it: `src/main.rs` (`forgectl`) and `src/bin/fctl.rs` (`fctl`). Cargo no longer warns on every build, and the 21 forge tests compile once instead of twice.

9. **Implemented `forge-supervisor` for real.** No longer a stub. Pure `std` — no new dependencies:
   - Spawns the vendor binary, polls it at 100ms, restarts on non-zero exit.
   - Exponential backoff, doubling from `initial_backoff_secs` to a `max_backoff_secs` cap.
   - Kills any run exceeding `tick_timeout_secs` and counts it as a crash (0 disables).
   - Stops with `Completed` on a clean exit, or `RestartsExhausted` when the budget runs out.
   - Reports progress via a `SupervisorEvent` callback so `workctl` owns all output.
   - 6 tests, including a real kill-on-timeout and a fail-then-recover case.

10. **Wired `workctl run` to the forge.** Appends `--db <path>` to the vendor args so the supervised forge targets the same database. New flags: `--vendor`, `--max-ticks`, `--dry-run`.

11. **Made `supervisor status|stop` real** via a PID file at `<db>.supervisor.pid` (supervisor PID on line 1, current vendor child on line 2, rewritten each restart). `stop` terminates the vendor *before* the supervisor so it cannot orphan a forge process. `status` detects and removes a stale PID file, which matters because SIGTERM kills the supervisor without unwinding its cleanup. Liveness and signals shell out to `kill` to avoid a `libc` dependency.

Verified end-to-end against the real binaries: supervised 2 forge ticks to a clean exit; watched backoff go 1s → 2s and give up after 2 restarts; confirmed `status` reports both PIDs, `stop` kills both with no orphan, and a later `status` cleans up the stale file.

**Current totals**: 102 tests (64 core + 21 forgectl + 11 workctl + 6 supervisor), clippy warning-free.

## Known remaining work

- **`workctl` still does not drive the agent.** `workctl run` supervises `forgectl auto-loop`, but nothing connects flows/skills to an actual inference call. There is no adapter that takes `flow prompt` output, sends it to a model, and feeds the reply back through `flow advance`. That is the next substantial feature, and the reason `workctl` exists.
- **No signal handler in the supervisor.** Relies on process-group sharing for Ctrl+C; a SIGKILL'd supervisor orphans its child. A real handler needs a signal crate, which conflicts with the no-system-dependencies constraint — worth revisiting if that constraint softens.
- **`memory_limit_bytes` is not enforced.** Needs `setrlimit`/cgroups, i.e. `libc`. The field round-trips but does nothing.
- **No schema versioning.** Bincode has no migration story; the `parsed` field change was a silent breaking change to any pre-existing `.forgectl.db`. A version byte prefix is under "Future considerations" in `architecture.md` and is looking overdue.
- `crates/flow/src/types.rs` still has `parsed: Option<serde_json::Value>`. Currently **safe** — those types are in-memory only and never bincode-persisted — but a loaded gun if anyone persists them later.

## Important constraints

- No system dependencies beyond the existing crates.
- `forgectl` must remain inference-agnostic.
- Keep the same coding style: clap derive, bincode persistence, minimal I/O in core.
- Do not create GitHub issues or PRs without explicit user permission.
