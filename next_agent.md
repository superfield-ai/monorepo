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
| `forge-supervisor` | `crates/supervisor` | Auto-loop supervision config (stub) |
| `forgectl` | `src/main.rs` | **Forge** CLI: features, phases, releases, CI, selection, worktrees, tick |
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

- `cargo test --workspace` — 64 core + 21 forgectl + 5 workctl, 0 failures.
- `cargo clippy --workspace --all-targets` — **zero warnings** (also cleaned 8 pre-existing ones in `forge-core`, `forge-flow`, `forge-git`).
- `forgectl --help` shows no skill/flow/supervisor commands.
- `workctl --help` shows skill/flow/supervisor commands.
- Manual smoke test: registered a skill + flow via `workctl`, ran a JSON-branching flow to completion, then confirmed `forgectl add-feature` on the same DB leaves `workctl`'s tables intact.

## Known remaining work

- **The supervisor is still a stub.** `workctl run` and `workctl supervisor status|stop` print their config and a `[stub]` notice. Process spawning, backoff restart, resource quotas, and SIGINT/SIGTERM shutdown are unimplemented — `crates/supervisor/src/lib.rs` has the config/status types only. There is no process tracking, so `status` and `stop` cannot report anything real yet.
- **`workctl` has no `run`-loop integration with `forgectl`.** The intended design is for it to drive `forgectl select-batch` / `tick` / feature commands; currently it does not invoke them at all.
- **Duplicate build target warning**: `src/main.rs` is listed as both the `forgectl` and `fctl` bin targets, so cargo warns on every build and `forgectl`'s tests run twice. Worth giving `fctl` a thin `src/bin/fctl.rs` shim, or dropping the alias.
- **No schema versioning.** Bincode has no migration story; the `parsed` field change above is a silent breaking change to any pre-existing `.forgectl.db`. A version byte prefix is listed under "Future considerations" in `architecture.md` and is looking more necessary.
- `crates/flow/src/types.rs` still has `parsed: Option<serde_json::Value>`. That is currently **safe** — those types are in-memory only and never bincode-persisted — but it is a loaded gun if anyone persists them later.

## Important constraints

- No system dependencies beyond the existing crates.
- `forgectl` must remain inference-agnostic.
- Keep the same coding style: clap derive, bincode persistence, minimal I/O in core.
- Do not create GitHub issues or PRs without explicit user permission.
