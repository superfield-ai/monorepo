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
| `forge-agent` | `crates/agent` | Spawns headless agent CLIs and extracts their replies |
| `forgectl` | `src/lib.rs` + `src/main.rs`, `src/bin/fctl.rs` | **Forge** CLI: features, phases, releases, CI, selection, worktrees, tick |
| `workctl` | `workctl/src/main.rs` | **Harness** CLI: skills, flows, vendors, supervisor |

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

- `cargo test --workspace` — 131 tests across all crates, 0 failures.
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

## Third session: agent vendors — workctl now drives real agents

12. **Added `forge-agent`** (`crates/agent`), which spawns headless agent CLIs as subprocesses and extracts their replies. Key decisions:
    - **Vendors are user-registered configs, not hardcoded integrations** — the same choice already made for the CI command. A new agent CLI is a registration, not a code change.
    - Spawned via `execve` directly, **never a shell**, so prompt text with quotes, newlines, `$(...)`, or backticks is inert. There is a test asserting a command-injection payload stays inert.
    - Stdout/stderr drained on separate threads, so a vendor emitting more than a pipe buffer cannot deadlock the poll loop (tested with >64KB of output).
    - A non-zero exit is an **error, not a reply** — feeding a diagnostic back into a flow as model output would corrupt the run.
    - Prompt delivery is `arg` (a `{prompt}` placeholder, validated at registration) or `stdin`. Output is plain text or a named top-level JSON field.

13. **Built-in presets** with honest confidence labels. `claude` is verified against Claude Code's docs (`--bare -p {prompt} --output-format json`, reply in `.result`). `codex` and `opencode` are shipped as **UNVERIFIED** best-effort defaults, flagged as such in `vendor preset` output and when installed — flags drift between versions. Antigravity was deliberately **omitted** rather than guessed at; `vendor register` covers it once someone confirms its headless invocation.

14. **`workctl vendor` commands**: `preset` (list/install), `register`, `list`, `show`, `delete`, `invoke` (one-off, for checking a registration).

15. **`workctl flow auto <flow|execution> --vendor <id>`** — the payoff. Builds each step's prompt (skills injected) → spawns the vendor → feeds the reply back through `flow_advance` → evaluates branch conditions → repeats until done. Saves after every step so an interrupted run stays resumable; passing an execution id resumes instead of starting fresh. `--max-steps` guards runaways.

Verified end-to-end with a fake CLI mimicking Claude Code's JSON envelope: a two-step branching flow ran to completion unattended, the `result` field was correctly unwrapped, skill injection reached the spawned process, a failing vendor stopped the run with a resume hint, and `--max-steps` + resume worked across invocations.

**Current totals**: 131 tests (64 core + 21 forgectl + 22 workctl + 18 agent + 6 supervisor), clippy warning-free.

## Known remaining work

- **Nothing connects `flow auto` to the forge plan yet.** `workctl run` supervises `forgectl auto-loop`, and `flow auto` drives an agent through a flow, but no flow yet consumes `forgectl select-next` output or writes results back as feature status changes. The obvious next step: a flow whose prompt embeds the selected feature's handoff, and a step that applies the agent's reply via `forgectl set-status` / `sync-all`. That is the last gap between "two working halves" and "an autonomous loop".
- **`codex` and `opencode` presets are unverified.** Someone with those CLIs installed should confirm the flags and update `crates/agent/src/presets.rs`. Antigravity has no preset at all.
- **No streaming.** `flow auto` blocks until a vendor exits, so a long agent run shows nothing until it finishes. Claude Code's `--output-format stream-json` would allow live progress.
- **No signal handler in the supervisor.** Relies on process-group sharing for Ctrl+C; a SIGKILL'd supervisor orphans its child. A real handler needs a signal crate, which conflicts with the no-system-dependencies constraint — worth revisiting if that constraint softens.
- **`memory_limit_bytes` is not enforced.** Needs `setrlimit`/cgroups, i.e. `libc`. The field round-trips but does nothing.
- **No schema versioning.** Bincode has no migration story; the `parsed` field change was a silent breaking change to any pre-existing `.forgectl.db`. A version byte prefix is under "Future considerations" in `architecture.md` and is looking overdue.
- `crates/flow/src/types.rs` still has `parsed: Option<serde_json::Value>`. Currently **safe** — those types are in-memory only and never bincode-persisted — but a loaded gun if anyone persists them later.

## Important constraints

- No system dependencies beyond the existing crates.
- `forgectl` must remain inference-agnostic.
- Keep the same coding style: clap derive, bincode persistence, minimal I/O in core.
- Do not create GitHub issues or PRs without explicit user permission.
